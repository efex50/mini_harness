<script setup lang="ts">
import { computed, nextTick, onMounted, ref, watch } from 'vue';
import {
  apiListProjects,
  deleteMainSkill,
  deleteProjectSkill,
  listMainSkills,
  listProjectSkills,
  putMainSkill,
  putProjectSkill,
} from '@/api/http';
import { formatBytes } from '@/lib/format';
import { useSessionStore } from '@/stores/session';
import { useStepUpStore } from '@/stores/stepUp';
import { useToastsStore } from '@/stores/toasts';
import type { Project, SkillEntry } from '@/types/api';

type SkillScope = 'main' | 'project';

const SKILL_NAME_RE = /^[a-z0-9_-]{1,64}$/;
const TIER_TITLE =
  'Trust tier is derived from where the skill lives: main: (server-wide) or project: (per project).';

const utf8Encoder = new TextEncoder();

const session = useSessionStore();
const stepUp = useStepUpStore();
const toasts = useToastsStore();

// The skill endpoints are admin-only on the server (rbac.rs), so the view mirrors that.
const canEdit = computed(() => session.isAdmin);

const scope = ref<SkillScope>('main');
const projects = ref<Project[]>([]);
const projectId = ref('');
const projectsLoading = ref(false);
const skills = ref<SkillEntry[]>([]);
const loading = ref(false);
const error = ref('');
/** Guards against out-of-order responses when the scope or project changes quickly. */
let loadSeq = 0;
let projectsSeq = 0;

const editorOpen = ref(false);
/** Set only when editing an existing skill; `null` means creating a new one. */
const editing = ref<SkillEntry | null>(null);
const draftName = ref('');
const draftContent = ref('');
const formError = ref('');
const saving = ref(false);
const deleteArmed = ref('');
const deletingName = ref('');

const nameInputRef = ref<HTMLInputElement | null>(null);
const contentInputRef = ref<HTMLTextAreaElement | null>(null);

const scopeReady = computed(() => scope.value === 'main' || projectId.value !== '');
const scopePrefix = computed(() =>
  scope.value === 'main' ? 'main:' : projectId.value ? `project:${projectId.value}` : 'project:'
);

function redactTokenStrings(text: string): string {
  return text
    .replace(/\bmht_[A-Za-z0-9_-]+\b/g, '[redacted]')
    .replace(/\bBearer\s+\S+/gi, 'Bearer [redacted]');
}

function safeMessage(err: unknown, fallback: string): string {
  const raw = err instanceof Error && err.message ? err.message : fallback;
  return redactTokenStrings(raw);
}

function byteSize(text: string): number {
  return utf8Encoder.encode(text).length;
}

/** Only the first 12 hex chars are shown; the full digest stays in the title attribute. */
function shortSha(sha: string): string {
  return sha ? sha.slice(0, 12) : '-';
}

function resetEditorState(): void {
  editorOpen.value = false;
  editing.value = null;
  draftName.value = '';
  draftContent.value = '';
  formError.value = '';
}

function closeEditor(): void {
  if (saving.value) return;
  resetEditorState();
}

function onEditorKeydown(event: KeyboardEvent): void {
  if (event.key === 'Escape' && !stepUp.visible) {
    closeEditor();
  }
}

async function openCreate(): Promise<void> {
  if (!canEdit.value || !scopeReady.value) return;
  editing.value = null;
  draftName.value = '';
  draftContent.value = '';
  formError.value = '';
  editorOpen.value = true;
  await nextTick();
  nameInputRef.value?.focus();
}

async function openEdit(skill: SkillEntry): Promise<void> {
  if (!canEdit.value) return;
  editing.value = skill;
  draftName.value = skill.name;
  draftContent.value = skill.content;
  formError.value = '';
  editorOpen.value = true;
  await nextTick();
  contentInputRef.value?.focus();
}

function insertTemplate(): void {
  if (saving.value) return;
  const name = draftName.value.trim() || 'my-skill';
  draftContent.value = `---\nname: ${name}\ndescription: Short summary of what this skill covers\n---\n\nInstructions for the agent...\n`;
}

async function loadProjects(): Promise<void> {
  if (!canEdit.value) return;
  const seq = ++projectsSeq;
  projectsLoading.value = true;
  try {
    const res = await apiListProjects();
    if (seq !== projectsSeq) return;
    projects.value = res.projects ?? [];
    if (!projects.value.some((p) => p.id === projectId.value)) {
      projectId.value = projects.value[0]?.id ?? '';
    }
  } catch (err) {
    if (seq === projectsSeq) {
      error.value = safeMessage(err, 'Failed to load projects');
    }
  } finally {
    if (seq === projectsSeq) {
      projectsLoading.value = false;
    }
  }
}

async function load(): Promise<void> {
  if (!canEdit.value) return;
  const seq = ++loadSeq;
  if (!scopeReady.value) {
    skills.value = [];
    loading.value = false;
    return;
  }
  loading.value = true;
  error.value = '';
  try {
    const res =
      scope.value === 'main' ? await listMainSkills() : await listProjectSkills(projectId.value);
    if (seq === loadSeq) {
      skills.value = res.skills ?? [];
    }
  } catch (err) {
    if (seq === loadSeq) {
      skills.value = [];
      error.value = safeMessage(err, 'Failed to load skills');
    }
  } finally {
    if (seq === loadSeq) {
      loading.value = false;
    }
  }
}

async function refresh(): Promise<void> {
  if (!canEdit.value) return;
  if (scope.value === 'project') {
    const prevProject = projectId.value;
    error.value = '';
    await loadProjects();
    if (projectId.value !== prevProject) {
      return;
    }
  }
  await load();
}

watch(scope, (next) => {
  if (next === 'project' && projects.value.length === 0) {
    void loadProjects();
  }
});

watch([scope, projectId], () => {
  resetEditorState();
  deleteArmed.value = '';
  skills.value = [];
  error.value = '';
  void load();
});

watch(canEdit, (allowed) => {
  if (allowed) {
    if (scope.value === 'project' && projects.value.length === 0) {
      void loadProjects();
    }
    void load();
  } else {
    resetEditorState();
    skills.value = [];
    projects.value = [];
    error.value = '';
  }
});

async function save(): Promise<void> {
  if (!canEdit.value || saving.value) return;
  if (!scopeReady.value) {
    formError.value = 'Select a project first.';
    return;
  }
  const name = draftName.value.trim();
  if (!name) {
    formError.value = 'Skill name is required.';
    return;
  }
  if (!SKILL_NAME_RE.test(name)) {
    formError.value =
      'Skill name must match [a-z0-9_-]{1,64} (lowercase letters, digits, underscores, or hyphens).';
    return;
  }
  if (!draftContent.value.trim()) {
    formError.value = 'SKILL.md content is required.';
    return;
  }

  saving.value = true;
  formError.value = '';
  try {
    const body = { content: draftContent.value };
    // A 403 with step_up_required is answered by the shared http layer (step-up modal), then retried.
    if (scope.value === 'main') {
      await putMainSkill(name, body);
    } else {
      await putProjectSkill(projectId.value, name, body);
    }
    toasts.pushToast('Skill saved', `${scopePrefix.value} ${name}`, 'success');
    resetEditorState();
    await load();
  } catch (err) {
    formError.value = safeMessage(err, 'Failed to save skill');
  } finally {
    saving.value = false;
  }
}

function onDeleteBlur(skillName: string): void {
  if (deleteArmed.value === skillName) {
    deleteArmed.value = '';
  }
}

async function remove(skill: SkillEntry): Promise<void> {
  if (!canEdit.value || deletingName.value === skill.name) return;
  if (deleteArmed.value !== skill.name) {
    deleteArmed.value = skill.name;
    return;
  }
  deleteArmed.value = '';
  deletingName.value = skill.name;
  try {
    if (scope.value === 'main') {
      await deleteMainSkill(skill.name);
    } else {
      await deleteProjectSkill(projectId.value, skill.name);
    }
    toasts.pushToast('Skill deleted', `${scopePrefix.value} ${skill.name}`, 'info');
    if (editing.value?.name === skill.name) {
      resetEditorState();
    }
    await load();
  } catch (err) {
    const msg = safeMessage(err, 'Failed to delete skill');
    error.value = msg;
    toasts.pushToast('Delete failed', msg, 'error');
  } finally {
    deletingName.value = '';
  }
}

onMounted(() => {
  if (canEdit.value) {
    void load();
  }
});
</script>

<template>
  <div class="page-container">
    <header class="page-header">
      <div>
        <h1 class="page-title">Skills</h1>
        <p class="page-subtitle">
          SKILL.md files for the Main Agent (<code class="mono">main:</code>) and registered projects
          (<code class="mono">project:&lt;id&gt;</code>). Content is displayed as plain text.
        </p>
      </div>
      <div v-if="canEdit" class="page-actions">
        <button
          type="button"
          class="btn btn-secondary btn-sm"
          :disabled="loading || projectsLoading"
          @click="refresh"
        >
          {{ loading || projectsLoading ? 'Loading...' : 'Refresh' }}
        </button>
        <button
          type="button"
          class="btn btn-primary btn-sm"
          :disabled="!scopeReady || projectsLoading"
          @click="openCreate"
        >
          New skill
        </button>
      </div>
    </header>

    <section v-if="!canEdit" class="card">
      <div class="empty-state">The admin role is required to view and edit skills.</div>
    </section>

    <template v-else>
      <div class="skill-scope-row">
        <div class="filter-tabs" role="tablist" aria-label="Skill scope">
          <button
            type="button"
            role="tab"
            class="tab-btn"
            :class="{ 'tab-btn-active': scope === 'main' }"
            :aria-selected="scope === 'main'"
            :disabled="saving"
            @click="scope = 'main'"
          >
            Main Agent (<span class="mono">main:</span>)
          </button>
          <button
            type="button"
            role="tab"
            class="tab-btn"
            :class="{ 'tab-btn-active': scope === 'project' }"
            :aria-selected="scope === 'project'"
            :disabled="saving"
            @click="scope = 'project'"
          >
            Project (<span class="mono">project:</span>)
          </button>
        </div>

        <label v-if="scope === 'project'" class="field-group skill-project-field">
          <span class="field-label">Project scope</span>
          <select
            v-model="projectId"
            class="select"
            :disabled="projectsLoading || projects.length === 0 || saving"
          >
            <option v-if="projectsLoading && projects.length === 0" value="">
              Loading projects...
            </option>
            <option v-else-if="projects.length === 0" value="">No projects registered</option>
            <option v-for="p in projects" :key="p.id" :value="p.id">
              {{ p.name }} (project:{{ p.id }})
            </option>
          </select>
        </label>
      </div>

      <div v-if="error" class="alert-error" role="alert">{{ error }}</div>

      <div class="skill-list">
        <section
          v-if="(loading || (scope === 'project' && projectsLoading)) && skills.length === 0"
          class="card"
        >
          <div class="empty-state">
            {{ scope === 'project' && projectsLoading && !projectId ? 'Loading projects...' : 'Loading skills...' }}
          </div>
        </section>

        <section v-else-if="error && skills.length === 0" class="card">
          <div class="empty-state">Unable to load skills for <code class="mono">{{ scopePrefix }}</code>.</div>
        </section>

        <section v-else-if="skills.length === 0" class="card">
          <div class="empty-state">
            {{
              scope === 'project' && !projectId
                ? 'No registered projects found. Register a project first.'
                : 'No skills in this scope yet.'
            }}
          </div>
        </section>

        <section v-for="s in skills" :key="s.name" class="card skill-card">
          <div class="skill-card-head">
            <div class="skill-title-group">
              <h2 class="skill-title">{{ s.name }}</h2>
              <span
                class="nav-badge mono"
                :class="scope === 'main' ? 'badge-indigo' : 'badge-emerald'"
                :title="TIER_TITLE"
              >
                {{ scopePrefix }}
              </span>
              <span
                class="nav-badge mono"
                :title="`${byteSize(s.content)} UTF-8 bytes`"
              >
                {{ formatBytes(byteSize(s.content)) }}
              </span>
              <span class="skill-sha mono" :title="`sha256: ${s.sha256}`">
                sha256 {{ shortSha(s.sha256) }}
              </span>
            </div>
            <div class="rmm-action-row">
              <button type="button" class="btn btn-secondary btn-xs" @click="openEdit(s)">
                View/Edit
              </button>
              <button
                type="button"
                class="btn btn-rose btn-xs"
                :disabled="deletingName === s.name"
                @click="remove(s)"
                @blur="onDeleteBlur(s.name)"
              >
                {{
                  deletingName === s.name
                    ? 'Deleting...'
                    : deleteArmed === s.name
                      ? 'Confirm delete'
                      : 'Delete'
                }}
              </button>
            </div>
          </div>
          <p v-if="s.description" class="skill-description">{{ s.description }}</p>
          <p v-else class="skill-description text-muted">No description provided.</p>
          <details class="skill-details">
            <summary>Show SKILL.md ({{ formatBytes(byteSize(s.content)) }})</summary>
            <pre class="skill-content-pre">{{ s.content }}</pre>
          </details>
        </section>
      </div>
    </template>

    <!-- Create / View / Edit Skill Modal -->
    <div
      v-if="editorOpen"
      class="task-modal-backdrop"
      role="dialog"
      aria-modal="true"
      aria-labelledby="skill-editor-title"
      @click.self="closeEditor"
      @keydown="onEditorKeydown"
    >
      <div class="task-modal skill-modal">
        <header class="task-modal-head">
          <div class="task-modal-title-group">
            <div>
              <h2 id="skill-editor-title" class="task-modal-title">
                {{ editing ? `Skill: ${editing.name}` : `New skill (${scopePrefix})` }}
              </h2>
              <p class="skill-modal-subtitle">
                Scope <span class="mono">{{ scopePrefix }}</span>
                <template v-if="editing">
                  · {{ formatBytes(byteSize(editing.content)) }} ·
                  <span class="mono" :title="`sha256: ${editing.sha256}`">
                    sha256 {{ shortSha(editing.sha256) }}
                  </span>
                </template>
              </p>
            </div>
          </div>
          <div class="task-modal-actions">
            <button
              type="button"
              class="btn btn-ghost btn-xs"
              aria-label="Close skill editor"
              :disabled="saving"
              @click="closeEditor"
            >
              &times;
            </button>
          </div>
        </header>

        <form class="task-modal-body skill-form" novalidate @submit.prevent="save">
          <div class="field-group">
            <label class="field-label" for="skill-name-input">Skill name</label>
            <input
              id="skill-name-input"
              ref="nameInputRef"
              v-model="draftName"
              type="text"
              class="input mono"
              maxlength="64"
              autocomplete="off"
              autocapitalize="off"
              spellcheck="false"
              placeholder="e.g. rust-errors"
              :disabled="editing !== null || saving"
              required
            />
            <span class="text-xs text-muted">
              1–64 characters matching <code class="mono">[a-z0-9_-]</code>.
            </span>
          </div>

          <div class="field-group">
            <div class="skill-content-head">
              <label class="field-label" for="skill-content-input">SKILL.md content</label>
              <div class="skill-content-meta">
                <span class="text-xs text-muted mono">{{ formatBytes(byteSize(draftContent)) }}</span>
                <button
                  v-if="!editing || !draftContent.trim()"
                  type="button"
                  class="btn btn-secondary btn-xs"
                  :disabled="saving"
                  @click="insertTemplate"
                >
                  Insert template
                </button>
              </div>
            </div>
            <textarea
              id="skill-content-input"
              ref="contentInputRef"
              v-model="draftContent"
              class="input mono skill-textarea"
              spellcheck="false"
              :disabled="saving"
              placeholder="---&#10;name: my-skill&#10;description: Short summary of when and how to use this skill&#10;---&#10;&#10;Instructions for the agent..."
              required
            ></textarea>
          </div>

          <p class="text-xs text-muted">
            Saving may require step-up re-authentication. Frontmatter requires
            <code class="mono">name</code> and <code class="mono">description</code>; content is
            rendered only as plain text.
          </p>

          <div v-if="formError" class="alert-error" role="alert">{{ formError }}</div>

          <div class="modal-footer">
            <button
              type="button"
              class="btn btn-ghost btn-sm"
              :disabled="saving"
              @click="closeEditor"
            >
              Cancel
            </button>
            <button type="submit" class="btn btn-primary btn-sm" :disabled="saving">
              {{ saving ? 'Saving...' : 'Save skill' }}
            </button>
          </div>
        </form>
      </div>
    </div>
  </div>
</template>
