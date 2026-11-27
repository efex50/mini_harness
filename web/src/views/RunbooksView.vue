<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref } from 'vue';
import { RouterLink, useRouter } from 'vue-router';
import {
  ApiError,
  createRunbook,
  deleteRunbook,
  fetchRunbooks,
  runRunbook,
  updateRunbook,
} from '@/api/http';
import { formatDurationMs, formatRelativeTime, formatTimestamp } from '@/lib/format';
import {
  detectPlaceholders,
  parseChoicesList,
  renderCommandPreview,
  splitCommandSegments,
  validateRunbookEditor,
  type EditorParamDraft,
} from '@/lib/runbooks';
import {
  collectKnownTags,
  matchOnlineWorkers,
  parseSelectorTokens,
  toggleSelectorToken,
} from '@/lib/selector';
import { useFleetStore } from '@/stores/fleet';
import { useSessionStore } from '@/stores/session';
import { useToastsStore } from '@/stores/toasts';
import type { Runbook, RunbookParam, RunbookPayload, RunbookRunRequest } from '@/types/api';

const router = useRouter();
const fleet = useFleetStore();
const session = useSessionStore();
const toasts = useToastsStore();

const runbooks = ref<Runbook[]>([]);
const loading = ref(false);
const loadError = ref('');
const searchQuery = ref('');
const deletingId = ref<string | null>(null);

// Editor modal state (admin)
const editorOpen = ref(false);
const editingId = ref<string | null>(null);
const edName = ref('');
const edDescription = ref('');
const edCommand = ref('');
const edParams = ref<EditorParamDraft[]>([]);
const edSelector = ref('all');
const edAllowOverride = ref(true);
const edTimeoutSecs = ref('');
const edMaxParallel = ref('');
const edSaving = ref(false);
const edError = ref('');
let nextParamKey = 1;

// Run dialog state (operator+)
const runTarget = ref<Runbook | null>(null);
const runParamValues = ref<Record<string, string>>({});
const runSelector = ref('');
const runSubmitting = ref(false);
const runError = ref('');

const knownTags = computed(() => collectKnownTags(fleet.workers));

const filteredRunbooks = computed(() => {
  const q = searchQuery.value.trim().toLowerCase();
  if (!q) return runbooks.value;
  return runbooks.value.filter((rb) =>
    [rb.name, rb.description, rb.command, rb.selector, rb.created_by, ...rb.params.map((p) => p.name)]
      .join(' ')
      .toLowerCase()
      .includes(q)
  );
});

const editorActiveTokens = computed(() => new Set(parseSelectorTokens(edSelector.value)));
const editorMatchedWorkers = computed(() => matchOnlineWorkers(fleet.workers, edSelector.value));
const detectedPlaceholders = computed(() => detectPlaceholders(edCommand.value));
const declaredParamNames = computed(() => {
  const names = new Set<string>();
  for (const p of edParams.value) {
    const trimmed = p.name.trim();
    if (trimmed) names.add(trimmed);
  }
  return names;
});

const runActiveTokens = computed(() => new Set(parseSelectorTokens(runSelector.value)));
const runEffectiveSelector = computed(() => {
  if (!runTarget.value) return '';
  return runTarget.value.allow_selector_override ? runSelector.value : runTarget.value.selector;
});
const runMatchedWorkers = computed(() =>
  matchOnlineWorkers(fleet.workers, runEffectiveSelector.value)
);
const runCommandPreview = computed(() => {
  if (!runTarget.value) return '';
  return renderCommandPreview(runTarget.value.command, runParamValues.value, runTarget.value.params);
});

function onlineMatchCount(selector: string): number {
  return matchOnlineWorkers(fleet.workers, selector).length;
}

async function loadRunbooks(silent = false): Promise<void> {
  if (loading.value) return;
  loading.value = true;
  if (!silent) loadError.value = '';
  try {
    const res = await fetchRunbooks();
    runbooks.value = res.runbooks ?? [];
  } catch (err) {
    const msg = err instanceof Error ? err.message : 'Failed to load runbooks';
    loadError.value = msg;
    if (!silent) {
      toasts.pushToast('Runbooks load failed', msg, 'error');
    }
  } finally {
    loading.value = false;
  }
}

function openCreateEditor(): void {
  if (!session.isAdmin) return;
  editingId.value = null;
  edName.value = '';
  edDescription.value = '';
  edCommand.value = '';
  edParams.value = [];
  edSelector.value = 'all';
  edAllowOverride.value = true;
  edTimeoutSecs.value = '';
  edMaxParallel.value = '';
  edError.value = '';
  editorOpen.value = true;
}

function openEditEditor(rb: Runbook): void {
  if (!session.isAdmin) return;
  editingId.value = rb.id;
  edName.value = rb.name;
  edDescription.value = rb.description;
  edCommand.value = rb.command;
  edParams.value = rb.params.map((p) => ({
    key: nextParamKey++,
    name: p.name,
    label: p.label ?? '',
    defaultValue: p.default ?? '',
    required: p.required,
    choicesRaw: p.choices ? p.choices.join(', ') : '',
  }));
  edSelector.value = rb.selector;
  edAllowOverride.value = rb.allow_selector_override;
  edTimeoutSecs.value = rb.timeout_ms !== null ? String(rb.timeout_ms / 1000) : '';
  edMaxParallel.value = rb.max_parallel !== null ? String(rb.max_parallel) : '';
  edError.value = '';
  editorOpen.value = true;
}

function closeEditor(): void {
  if (edSaving.value) return;
  editorOpen.value = false;
  editingId.value = null;
  edError.value = '';
}

function addParamRow(prefillName = ''): void {
  edParams.value.push({
    key: nextParamKey++,
    name: prefillName,
    label: '',
    defaultValue: '',
    required: true,
    choicesRaw: '',
  });
}

function removeParamRow(key: number): void {
  edParams.value = edParams.value.filter((p) => p.key !== key);
}

function toggleEditorChip(token: string): void {
  edSelector.value = toggleSelectorToken(edSelector.value, token);
}

async function handleSaveEditor(): Promise<void> {
  if (!session.isAdmin || edSaving.value) return;
  edError.value = '';

  const validationErrors = validateRunbookEditor({
    name: edName.value,
    command: edCommand.value,
    selector: edSelector.value,
    params: edParams.value,
    timeoutSecs: edTimeoutSecs.value,
    maxParallel: edMaxParallel.value,
  });
  if (validationErrors.length > 0) {
    edError.value = validationErrors.join(' ');
    return;
  }

  const paramsPayload: RunbookParam[] = edParams.value.map((p) => {
    const choices = parseChoicesList(p.choicesRaw);
    return {
      name: p.name.trim(),
      label: p.label.trim() ? p.label.trim() : null,
      default: p.defaultValue !== '' ? p.defaultValue : null,
      required: p.required,
      choices: choices.length > 0 ? choices : null,
    };
  });

  const timeoutRaw = edTimeoutSecs.value.trim();
  const maxParRaw = edMaxParallel.value.trim();

  const payload: RunbookPayload = {
    name: edName.value.trim(),
    description: edDescription.value.trim(),
    command: edCommand.value,
    params: paramsPayload,
    selector: edSelector.value.trim(),
    allow_selector_override: edAllowOverride.value,
    timeout_ms: timeoutRaw !== '' ? Math.round(Number(timeoutRaw) * 1000) : null,
    max_parallel: maxParRaw !== '' ? Math.floor(Number(maxParRaw)) : null,
  };

  edSaving.value = true;
  try {
    if (editingId.value) {
      const res = await updateRunbook(editingId.value, payload);
      const idx = runbooks.value.findIndex((r) => r.id === res.runbook.id);
      if (idx >= 0) {
        runbooks.value[idx] = res.runbook;
      } else {
        await loadRunbooks(true);
      }
      toasts.pushToast('Runbook updated', res.runbook.name, 'success');
    } else {
      const res = await createRunbook(payload);
      runbooks.value = [res.runbook, ...runbooks.value];
      toasts.pushToast('Runbook created', res.runbook.name, 'success');
    }
    editorOpen.value = false;
    editingId.value = null;
  } catch (err) {
    edError.value =
      err instanceof ApiError || err instanceof Error ? err.message : 'Failed to save runbook';
  } finally {
    edSaving.value = false;
  }
}

async function handleDelete(rb: Runbook): Promise<void> {
  if (!session.isAdmin || deletingId.value) return;
  const confirmed = window.confirm(`Delete runbook "${rb.name}"? This cannot be undone.`);
  if (!confirmed) return;

  deletingId.value = rb.id;
  try {
    await deleteRunbook(rb.id);
    runbooks.value = runbooks.value.filter((item) => item.id !== rb.id);
    toasts.pushToast('Runbook deleted', rb.name, 'info');
  } catch (err) {
    const msg = err instanceof Error ? err.message : 'Failed to delete runbook';
    toasts.pushToast('Delete failed', msg, 'error');
  } finally {
    deletingId.value = null;
  }
}

function openRunDialog(rb: Runbook): void {
  if (!session.canOperate) return;
  runTarget.value = rb;
  const initial: Record<string, string> = {};
  for (const param of rb.params) {
    initial[param.name] = param.default ?? '';
  }
  runParamValues.value = initial;
  runSelector.value = rb.selector;
  runError.value = '';
}

function closeRunDialog(): void {
  if (runSubmitting.value) return;
  runTarget.value = null;
  runParamValues.value = {};
  runSelector.value = '';
  runError.value = '';
}

function toggleRunChip(token: string): void {
  runSelector.value = toggleSelectorToken(runSelector.value, token);
}

async function handleConfirmRun(): Promise<void> {
  const rb = runTarget.value;
  if (!rb || !session.canOperate || runSubmitting.value) return;
  runError.value = '';

  for (const param of rb.params) {
    const val = runParamValues.value[param.name] ?? '';
    if (param.required && val === '') {
      runError.value = `Parameter "${param.label || param.name}" is required.`;
      return;
    }
  }

  if (rb.allow_selector_override && !runSelector.value.trim()) {
    runError.value = 'Selector cannot be empty.';
    return;
  }

  const paramsPayload: Record<string, string> = {};
  for (const param of rb.params) {
    paramsPayload[param.name] = runParamValues.value[param.name] ?? '';
  }

  const req: RunbookRunRequest = { params: paramsPayload };
  if (rb.allow_selector_override) {
    req.selector = runSelector.value.trim();
  }

  runSubmitting.value = true;
  try {
    const res = await runRunbook(rb.id, req);
    runTarget.value = null;
    toasts.pushToast(
      'Runbook started',
      `${rb.name} on ${res.workers.length} ${res.workers.length === 1 ? 'worker' : 'workers'} (${res.bulk_id})`,
      'success'
    );
    await router.push({ path: '/bulk', query: { run: res.bulk_id } });
  } catch (err) {
    runError.value =
      err instanceof ApiError || err instanceof Error ? err.message : 'Failed to run runbook';
  } finally {
    runSubmitting.value = false;
  }
}

function handleKeydown(event: KeyboardEvent): void {
  if (event.key !== 'Escape') return;
  if (runTarget.value) {
    closeRunDialog();
  } else if (editorOpen.value) {
    closeEditor();
  }
}

onMounted(() => {
  window.addEventListener('keydown', handleKeydown);
  void fleet.refreshWorkers();
  void loadRunbooks();
});

onBeforeUnmount(() => {
  window.removeEventListener('keydown', handleKeydown);
});
</script>

<template>
  <div class="page-container">
    <header class="page-header">
      <div>
        <h1 class="page-title">Runbooks</h1>
        <p class="page-subtitle">
          Saved parameterized shell commands for repeatable fleet execution.
        </p>
        <p v-if="!session.canOperate" class="perm-note">
          Read-only view: running runbooks requires operator; creating or editing requires admin.
        </p>
        <p v-else-if="!session.isAdmin" class="perm-note">
          Operator mode: you can run runbooks; creating, editing, or deleting requires admin.
        </p>
      </div>
      <div class="page-actions">
        <button
          type="button"
          class="btn btn-secondary btn-sm"
          :disabled="loading"
          @click="loadRunbooks()"
        >
          {{ loading ? 'Refreshing...' : 'Refresh' }}
        </button>
        <button
          v-if="session.isAdmin"
          type="button"
          class="btn btn-primary btn-sm"
          data-testid="new-runbook-btn"
          @click="openCreateEditor()"
        >
          New runbook
        </button>
      </div>
    </header>

    <div class="toolbar-row">
      <input
        v-model="searchQuery"
        type="search"
        class="input input-search"
        placeholder="Filter runbooks by name, command, selector, parameter..."
      />
      <span class="badge-subtle">
        {{ filteredRunbooks.length }} {{ filteredRunbooks.length === 1 ? 'runbook' : 'runbooks' }}
      </span>
    </div>

    <section v-if="loadError && runbooks.length === 0" class="card">
      <div class="alert-error">{{ loadError }}</div>
    </section>

    <section v-else-if="loading && runbooks.length === 0" class="card">
      <div class="empty-state">Loading runbooks...</div>
    </section>

    <section v-else-if="filteredRunbooks.length === 0" class="card">
      <div class="empty-state">
        <template v-if="runbooks.length === 0">
          No runbooks defined yet.
          <template v-if="session.isAdmin">Click "New runbook" to create one.</template>
        </template>
        <template v-else>No runbooks match "{{ searchQuery }}".</template>
      </div>
    </section>

    <div v-else class="runbooks-grid">
      <article
        v-for="rb in filteredRunbooks"
        :key="rb.id"
        class="card runbook-card"
        :data-testid="`runbook-card-${rb.id}`"
      >
        <header class="runbook-card-head">
          <div class="runbook-title-block">
            <div class="runbook-title-row">
              <h2 class="runbook-name">{{ rb.name }}</h2>
              <span v-if="rb.allow_selector_override" class="badge-subtle">override allowed</span>
              <span v-if="rb.timeout_ms !== null" class="badge-subtle mono">
                timeout {{ formatDurationMs(rb.timeout_ms) }}
              </span>
              <span v-if="rb.max_parallel !== null" class="badge-subtle mono">
                max {{ rb.max_parallel }}
              </span>
            </div>
            <p v-if="rb.description" class="runbook-desc">{{ rb.description }}</p>
          </div>

          <div class="runbook-card-actions">
            <button
              v-if="session.canOperate"
              type="button"
              class="btn btn-primary btn-sm"
              :data-testid="`runbook-run-${rb.id}`"
              @click="openRunDialog(rb)"
            >
              Run
            </button>
            <button
              v-if="session.isAdmin"
              type="button"
              class="btn btn-secondary btn-sm"
              :data-testid="`runbook-edit-${rb.id}`"
              @click="openEditEditor(rb)"
            >
              Edit
            </button>
            <button
              v-if="session.isAdmin"
              type="button"
              class="btn btn-rose btn-sm"
              :disabled="deletingId === rb.id"
              :data-testid="`runbook-delete-${rb.id}`"
              @click="handleDelete(rb)"
            >
              {{ deletingId === rb.id ? 'Deleting...' : 'Delete' }}
            </button>
          </div>
        </header>

        <pre class="runbook-command mono"><template
          v-for="(seg, idx) in splitCommandSegments(rb.command)"
          :key="idx"
        ><span
            v-if="seg.isPlaceholder"
            class="runbook-placeholder"
            :class="{ 'runbook-placeholder-invalid': !seg.validName }"
          >{{ seg.text }}</span><template v-else>{{ seg.text }}</template></template></pre>

        <div class="runbook-meta-grid">
          <div class="runbook-meta-item">
            <span class="runbook-meta-label">Default selector</span>
            <div class="runbook-meta-value">
              <code class="tag-chip mono">{{ rb.selector }}</code>
              <span
                class="badge-subtle"
                :class="onlineMatchCount(rb.selector) > 0 ? 'badge-emerald' : 'badge-amber'"
              >
                {{ onlineMatchCount(rb.selector) }} online
              </span>
            </div>
          </div>

          <div class="runbook-meta-item">
            <span class="runbook-meta-label">Parameters ({{ rb.params.length }})</span>
            <div v-if="rb.params.length > 0" class="tag-list">
              <span
                v-for="p in rb.params"
                :key="p.name"
                class="tag-chip mono"
                :title="[
                  p.label || p.name,
                  p.required ? 'required' : 'optional',
                  p.default ? `default: ${p.default}` : '',
                  p.choices?.length ? `choices: ${p.choices.join(', ')}` : '',
                ].filter(Boolean).join(' · ')"
              >
                {{ p.name }}<span v-if="p.required" class="text-rose">*</span>
                <template v-if="p.default !== null && p.default !== undefined && p.default !== ''">
                  ={{ p.default }}
                </template>
                <template v-if="p.choices && p.choices.length > 0">
                  [{{ p.choices.join('|') }}]
                </template>
              </span>
            </div>
            <span v-else class="text-xs text-muted">None</span>
          </div>

          <div class="runbook-meta-item">
            <span class="runbook-meta-label">Last run</span>
            <div class="runbook-meta-value text-xs">
              <template v-if="rb.last_bulk_id">
                <RouterLink
                  v-if="session.canOperate"
                  :to="{ path: '/bulk', query: { run: rb.last_bulk_id } }"
                  class="runbook-last-run-link mono"
                  :title="rb.last_run_ms ? formatTimestamp(rb.last_run_ms) : rb.last_bulk_id"
                >
                  {{ rb.last_bulk_id }}
                </RouterLink>
                <span v-else class="mono">{{ rb.last_bulk_id }}</span>
                <span
                  v-if="rb.last_run_ms"
                  class="text-muted"
                  :title="formatTimestamp(rb.last_run_ms)"
                >
                  · {{ formatRelativeTime(rb.last_run_ms) }}
                </span>
              </template>
              <span v-else class="text-muted">Never run</span>
            </div>
          </div>

          <div class="runbook-meta-item">
            <span class="runbook-meta-label">Created / Updated</span>
            <div class="runbook-meta-value text-xs text-muted">
              <span>by {{ rb.created_by || 'admin' }}</span>
              <span :title="formatTimestamp(rb.updated_ms)">
                · updated {{ formatRelativeTime(rb.updated_ms) }}
              </span>
            </div>
          </div>
        </div>
      </article>
    </div>

    <!-- Admin Create / Edit Modal -->
    <div
      v-if="editorOpen"
      class="task-modal-backdrop"
      role="dialog"
      aria-modal="true"
      aria-labelledby="runbook-editor-title"
      @click.self="closeEditor()"
    >
      <div class="task-modal runbook-modal">
        <header class="task-modal-head">
          <div class="task-modal-title-group">
            <h2 id="runbook-editor-title" class="task-modal-title">
              {{ editingId ? 'Edit runbook' : 'New runbook' }}
            </h2>
          </div>
          <div class="task-modal-actions">
            <button
              type="button"
              class="btn btn-ghost btn-xs"
              :disabled="edSaving"
              @click="closeEditor()"
            >
              Close
            </button>
          </div>
        </header>

        <form class="task-modal-body runbook-modal-form" @submit.prevent="handleSaveEditor()">
          <div class="field-group">
            <label class="field-label" for="rb-ed-name">Name</label>
            <input
              id="rb-ed-name"
              v-model="edName"
              type="text"
              class="input"
              placeholder="Restart service across fleet"
              :disabled="edSaving"
              required
            />
          </div>

          <div class="field-group">
            <label class="field-label" for="rb-ed-desc">Description</label>
            <input
              id="rb-ed-desc"
              v-model="edDescription"
              type="text"
              class="input"
              placeholder="What this runbook does and when to use it"
              :disabled="edSaving"
            />
          </div>

          <div class="field-group">
            <label class="field-label" for="rb-ed-cmd">
              Command (use <code class="mono">&#123;&#123;param_name&#125;&#125;</code> placeholders; server shell-quotes values)
            </label>
            <textarea
              id="rb-ed-cmd"
              v-model="edCommand"
              class="input mono bulk-command-textarea"
              rows="4"
              placeholder="systemctl restart {{service}} && systemctl status {{service}} --no-pager"
              :disabled="edSaving"
              required
            ></textarea>

            <div class="runbook-detected-row" data-testid="detected-placeholders">
              <span class="text-xs text-muted">Detected placeholders:</span>
              <span v-if="detectedPlaceholders.length === 0" class="text-xs text-muted">None</span>
              <template v-else>
                <span
                  v-for="ph in detectedPlaceholders"
                  :key="ph.name"
                  class="runbook-detected-chip mono"
                  :class="
                    !ph.valid
                      ? 'tone-rose'
                      : declaredParamNames.has(ph.name)
                        ? 'tone-emerald'
                        : 'tone-amber'
                  "
                >
                  <span>&#123;&#123;{{ ph.name }}&#125;&#125;</span>
                  <span v-if="!ph.valid" class="text-xs">(invalid)</span>
                  <button
                    v-else-if="!declaredParamNames.has(ph.name)"
                    type="button"
                    class="runbook-declare-btn"
                    title="Add parameter definition"
                    @click="addParamRow(ph.name)"
                  >
                    + declare
                  </button>
                </span>
              </template>
            </div>
          </div>

          <div class="runbook-params-section">
            <div class="runbook-params-head">
              <span class="field-label">Parameters</span>
              <button
                type="button"
                class="btn btn-secondary btn-xs"
                :disabled="edSaving"
                @click="addParamRow()"
              >
                + Add parameter
              </button>
            </div>

            <div v-if="edParams.length === 0" class="text-xs text-muted">
              No parameters declared. Add one if your command uses placeholders.
            </div>

            <div v-else class="runbook-params-list">
              <div v-for="(param, idx) in edParams" :key="param.key" class="runbook-param-row">
                <div class="runbook-param-fields">
                  <div class="field-group">
                    <label class="field-label" :for="`rb-p-name-${param.key}`">Name</label>
                    <input
                      :id="`rb-p-name-${param.key}`"
                      v-model="param.name"
                      type="text"
                      class="input mono"
                      placeholder="service"
                      :disabled="edSaving"
                      required
                    />
                  </div>
                  <div class="field-group">
                    <label class="field-label" :for="`rb-p-label-${param.key}`">Label</label>
                    <input
                      :id="`rb-p-label-${param.key}`"
                      v-model="param.label"
                      type="text"
                      class="input"
                      placeholder="Service name"
                      :disabled="edSaving"
                    />
                  </div>
                  <div class="field-group">
                    <label class="field-label" :for="`rb-p-def-${param.key}`">Default</label>
                    <input
                      :id="`rb-p-def-${param.key}`"
                      v-model="param.defaultValue"
                      type="text"
                      class="input mono"
                      placeholder="nginx"
                      :disabled="edSaving"
                    />
                  </div>
                  <div class="field-group">
                    <label class="field-label" :for="`rb-p-choices-${param.key}`">
                      Choices (comma list)
                    </label>
                    <input
                      :id="`rb-p-choices-${param.key}`"
                      v-model="param.choicesRaw"
                      type="text"
                      class="input mono"
                      placeholder="nginx, caddy, haproxy"
                      :disabled="edSaving"
                    />
                  </div>
                </div>

                <div class="runbook-param-controls">
                  <label class="runbook-checkbox-label">
                    <input
                      :id="`rb-p-req-${param.key}`"
                      v-model="param.required"
                      type="checkbox"
                      :disabled="edSaving"
                    />
                    <span>Required</span>
                  </label>
                  <button
                    type="button"
                    class="btn btn-rose btn-xs"
                    :disabled="edSaving"
                    :aria-label="`Remove parameter ${param.name || idx + 1}`"
                    @click="removeParamRow(param.key)"
                  >
                    Remove
                  </button>
                </div>
              </div>
            </div>
          </div>

          <div class="field-group">
            <div class="runbook-selector-head">
              <label class="field-label" for="rb-ed-selector">Default selector</label>
              <span
                class="badge-subtle"
                :class="editorMatchedWorkers.length > 0 ? 'badge-emerald' : 'badge-amber'"
                data-testid="editor-match-preview"
              >
                matches {{ editorMatchedWorkers.length }}
                {{ editorMatchedWorkers.length === 1 ? 'worker' : 'workers' }}
              </span>
            </div>
            <input
              id="rb-ed-selector"
              v-model="edSelector"
              type="text"
              class="input mono"
              placeholder="all, tag:linux, worker-1"
              :disabled="edSaving"
              required
            />
            <div class="bulk-chip-row" aria-label="Selector helper chips">
              <button
                type="button"
                class="bulk-helper-chip mono"
                :class="{ 'bulk-helper-chip-active': editorActiveTokens.has('all') }"
                @click="toggleEditorChip('all')"
              >
                all
              </button>
              <button
                v-for="tag in knownTags"
                :key="tag"
                type="button"
                class="bulk-helper-chip mono"
                :class="{ 'bulk-helper-chip-active': editorActiveTokens.has(`tag:${tag}`) }"
                @click="toggleEditorChip(`tag:${tag}`)"
              >
                tag:{{ tag }}
              </button>
            </div>
          </div>

          <div class="runbook-options-grid">
            <label class="runbook-checkbox-label">
              <input
                id="rb-ed-override"
                v-model="edAllowOverride"
                type="checkbox"
                :disabled="edSaving"
              />
              <span>Allow selector override when running</span>
            </label>

            <div class="field-group">
              <label class="field-label" for="rb-ed-timeout">Timeout (s)</label>
              <input
                id="rb-ed-timeout"
                v-model="edTimeoutSecs"
                type="number"
                min="1"
                step="1"
                class="input mono"
                placeholder="Default"
                :disabled="edSaving"
              />
            </div>

            <div class="field-group">
              <label class="field-label" for="rb-ed-parallel">Max parallel</label>
              <input
                id="rb-ed-parallel"
                v-model="edMaxParallel"
                type="number"
                min="1"
                step="1"
                class="input mono"
                placeholder="Default"
                :disabled="edSaving"
              />
            </div>
          </div>

          <div v-if="edError" class="alert-error" data-testid="runbook-editor-error">
            {{ edError }}
          </div>

          <footer class="runbook-modal-footer">
            <button
              type="button"
              class="btn btn-ghost btn-sm"
              :disabled="edSaving"
              @click="closeEditor()"
            >
              Cancel
            </button>
            <button
              type="submit"
              class="btn btn-primary btn-sm"
              :disabled="edSaving"
              data-testid="runbook-editor-submit"
            >
              {{ edSaving ? 'Saving...' : editingId ? 'Save changes' : 'Create runbook' }}
            </button>
          </footer>
        </form>
      </div>
    </div>

    <!-- Operator+ Run Dialog Modal -->
    <div
      v-if="runTarget"
      class="task-modal-backdrop"
      role="dialog"
      aria-modal="true"
      aria-labelledby="runbook-run-title"
      @click.self="closeRunDialog()"
    >
      <div class="task-modal runbook-modal">
        <header class="task-modal-head">
          <div class="task-modal-title-group">
            <h2 id="runbook-run-title" class="task-modal-title">Run: {{ runTarget.name }}</h2>
          </div>
          <div class="task-modal-actions">
            <button
              type="button"
              class="btn btn-ghost btn-xs"
              :disabled="runSubmitting"
              @click="closeRunDialog()"
            >
              Close
            </button>
          </div>
        </header>

        <form class="task-modal-body runbook-modal-form" @submit.prevent="handleConfirmRun()">
          <p v-if="runTarget.description" class="runbook-desc">{{ runTarget.description }}</p>

          <div v-if="runTarget.params.length > 0" class="runbook-run-params">
            <div v-for="param in runTarget.params" :key="param.name" class="field-group">
              <label class="field-label" :for="`rb-run-param-${param.name}`">
                <span>{{ param.label || param.name }}</span>
                <span v-if="param.required" class="text-rose" title="Required"> *</span>
                <span v-if="param.label && param.label !== param.name" class="mono text-xs text-muted">
                  ({{ param.name }})
                </span>
              </label>

              <select
                v-if="param.choices && param.choices.length > 0"
                :id="`rb-run-param-${param.name}`"
                v-model="runParamValues[param.name]"
                class="select mono"
                :required="param.required"
                :disabled="runSubmitting"
              >
                <option value="" :disabled="param.required">-- Select {{ param.name }} --</option>
                <option v-for="choice in param.choices" :key="choice" :value="choice">
                  {{ choice }}
                </option>
              </select>

              <input
                v-else
                :id="`rb-run-param-${param.name}`"
                v-model="runParamValues[param.name]"
                type="text"
                class="input mono"
                :placeholder="param.default ?? `Enter ${param.name}`"
                :required="param.required"
                :disabled="runSubmitting"
              />
            </div>
          </div>

          <div class="field-group">
            <div class="runbook-selector-head">
              <label class="field-label" for="rb-run-selector">
                {{ runTarget.allow_selector_override ? 'Selector' : 'Target selector (locked)' }}
              </label>
              <span
                class="badge-subtle"
                :class="runMatchedWorkers.length > 0 ? 'badge-emerald' : 'badge-amber'"
                data-testid="run-match-preview"
              >
                matches {{ runMatchedWorkers.length }} online
                {{ runMatchedWorkers.length === 1 ? 'worker' : 'workers' }}
              </span>
            </div>

            <template v-if="runTarget.allow_selector_override">
              <input
                id="rb-run-selector"
                v-model="runSelector"
                type="text"
                class="input mono"
                placeholder="all, tag:linux, worker-1"
                :disabled="runSubmitting"
                required
              />
              <div class="bulk-chip-row" aria-label="Selector helper chips">
                <button
                  type="button"
                  class="bulk-helper-chip mono"
                  :class="{ 'bulk-helper-chip-active': runActiveTokens.has('all') }"
                  @click="toggleRunChip('all')"
                >
                  all
                </button>
                <button
                  v-for="tag in knownTags"
                  :key="tag"
                  type="button"
                  class="bulk-helper-chip mono"
                  :class="{ 'bulk-helper-chip-active': runActiveTokens.has(`tag:${tag}`) }"
                  @click="toggleRunChip(`tag:${tag}`)"
                >
                  tag:{{ tag }}
                </button>
              </div>
            </template>
            <div v-else class="runbook-locked-selector mono">
              {{ runTarget.selector }}
            </div>
          </div>

          <div class="field-group">
            <span class="field-label">Command preview (shell-quoted)</span>
            <pre class="runbook-command mono" data-testid="runbook-command-preview">{{ runCommandPreview }}</pre>
          </div>

          <div v-if="runError" class="alert-error" data-testid="runbook-run-error">
            {{ runError }}
          </div>

          <footer class="runbook-modal-footer">
            <button
              type="button"
              class="btn btn-ghost btn-sm"
              :disabled="runSubmitting"
              @click="closeRunDialog()"
            >
              Cancel
            </button>
            <button
              type="submit"
              class="btn btn-primary btn-sm"
              :disabled="runSubmitting"
              data-testid="runbook-run-submit"
            >
              {{ runSubmitting ? 'Starting...' : 'Run now' }}
            </button>
          </footer>
        </form>
      </div>
    </div>
  </div>
</template>
