<script setup lang="ts">
import { computed, onMounted, ref, watch } from 'vue';
import {
  apiListProjects,
  deleteMainSkill,
  deleteProjectSkill,
  fetchMainSkills,
  fetchProjectSkills,
  putMainSkill,
  putProjectSkill,
} from '@/api/http';
import { useSessionStore } from '@/stores/session';
import { useToastsStore } from '@/stores/toasts';
import type { Project, SkillEntry } from '@/types/api';

type SkillScope = 'main' | 'project';

const TIER_TITLE =
  'Trust tier is derived from where the skill lives: main: (server-wide) or project: (per project).';

const session = useSessionStore();
const toasts = useToastsStore();

// The skill endpoints are admin-only on the server (rbac.rs), so the view mirrors that.
const canEdit = computed(() => session.isAdmin);

const scope = ref<SkillScope>('main');
const projects = ref<Project[]>([]);
const projectId = ref('');
const skills = ref<SkillEntry[]>([]);
const loading = ref(false);
const error = ref('');
/** Guards against out-of-order responses when the scope or project changes quickly. */
let loadSeq = 0;

const editorOpen = ref(false);
/** Set only when editing an existing skill; `null` means creating a new one. */
const editing = ref<SkillEntry | null>(null);
const draftName = ref('');
const draftContent = ref('');
const formError = ref('');
const saving = ref(false);
const deleteArmed = ref('');

const tierLabel = computed(() => (scope.value === 'main' ? 'main' : 'project'));
const scopeReady = computed(() => scope.value === 'main' || projectId.value !== '');

function message(err: unknown, fallback: string): string {
  return err instanceof Error ? err.message : fallback;
}

/** Only the first 12 hex chars are shown; the full digest stays in the title attribute. */
function shortSha(sha: string): string {
  return sha ? sha.slice(0, 12) : '-';
}

function closeEditor(): void {
  editorOpen.value = false;
  editing.value = null;
  draftName.value = '';
  draftContent.value = '';
  formError.value = '';
}

function openCreate(): void {
  if (!canEdit.value || !scopeReady.value) return;
  editing.value = null;
  draftName.value = '';
  draftContent.value = '';
  formError.value = '';
  editorOpen.value = true;
}

function openEdit(skill: SkillEntry): void {
  if (!canEdit.value) return;
  editing.value = skill;
  draftName.value = skill.name;
  draftContent.value = skill.content;
  formError.value = '';
  editorOpen.value = true;
}

async function loadProjects(): Promise<void> {
  try {
    projects.value = (await apiListProjects()).projects;
    if (!projects.value.some((p) => p.id === projectId.value)) {
      projectId.value = projects.value[0]?.id ?? '';
    }
  } catch (err) {
    error.value = message(err, 'Failed to load projects');
  }
}

async function load(): Promise<void> {
  if (!canEdit.value) return;
  const seq = ++loadSeq;
  if (!scopeReady.value) {
    skills.value = [];
    return;
  }
  loading.value = true;
  error.value = '';
  try {
    const res =
      scope.value === 'main' ? await fetchMainSkills() : await fetchProjectSkills(projectId.value);
    if (seq === loadSeq) skills.value = res.skills;
  } catch (err) {
    if (seq === loadSeq) {
      skills.value = [];
      error.value = message(err, 'Failed to load skills');
    }
  } finally {
    if (seq === loadSeq) loading.value = false;
  }
}

watch(scope, (next) => {
  if (next === 'project' && projects.value.length === 0) void loadProjects();
});

watch([scope, projectId], () => {
  closeEditor();
  deleteArmed.value = '';
  void load();
});

async function save(): Promise<void> {
  if (!canEdit.value || saving.value) return;
  const name = draftName.value.trim();
  if (!name) {
    formError.value = 'Skill name is required.';
    return;
  }
  if (!draftContent.value.trim()) {
    formError.value = 'Skill content is required.';
    return;
  }
  if (!scopeReady.value) {
    formError.value = 'Select a project first.';
    return;
  }

  saving.value = true;
  formError.value = '';
  try {
    // A 403 with step_up_required is answered by the shared http layer (step-up modal), then retried.
    if (scope.value === 'main') {
      await putMainSkill(name, draftContent.value);
    } else {
      await putProjectSkill(projectId.value, name, draftContent.value);
    }
    toasts.pushToast('Skill saved', `${tierLabel.value}: ${name}`, 'success');
    closeEditor();
    await load();
  } catch (err) {
    formError.value = message(err, 'Failed to save skill');
  } finally {
    saving.value = false;
  }
}

async function remove(skill: SkillEntry): Promise<void> {
  if (!canEdit.value) return;
  if (deleteArmed.value !== skill.name) {
    deleteArmed.value = skill.name;
    return;
  }
  deleteArmed.value = '';
  try {
    if (scope.value === 'main') {
      await deleteMainSkill(skill.name);
    } else {
      await deleteProjectSkill(projectId.value, skill.name);
    }
    toasts.pushToast('Skill deleted', `${tierLabel.value}: ${skill.name}`, 'info');
    if (editing.value?.name === skill.name) closeEditor();
    await load();
  } catch (err) {
    toasts.pushToast('Delete failed', message(err, 'Failed to delete skill'), 'error');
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
        <h1 class="page-title">Skills</h1>
        <p class="page-subtitle">
          SKILL.md files for the main agent and for each project. Content is shown as plain text.
        </p>
      </div>
      <div v-if="canEdit" class="page-actions">
        <button type="button" class="btn btn-secondary btn-sm" :disabled="loading" @click="load">
          {{ loading ? 'Loading...' : 'Refresh' }}
        </button>
        <button type="button" class="btn btn-primary btn-sm" :disabled="!scopeReady" @click="openCreate">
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
            @click="scope = 'main'"
          >
            Main
          </button>
          <button
            type="button"
            role="tab"
            class="tab-btn"
            :class="{ 'tab-btn-active': scope === 'project' }"
            :aria-selected="scope === 'project'"
            @click="scope = 'project'"
          >
            Project
          </button>
        </div>
        <label v-if="scope === 'project'" class="field-group skill-project-field">
          <span class="field-label">Project</span>
          <select v-model="projectId" class="select" :disabled="projects.length === 0">
            <option v-if="projects.length === 0" value="">No projects</option>
            <option v-for="p in projects" :key="p.id" :value="p.id">{{ p.name }} ({{ p.id }})</option>
          </select>
        </label>
      </div>

      <div v-if="error" class="alert-error" role="alert">{{ error }}</div>

      <section v-if="editorOpen" class="card">
        <form class="skill-form" @submit.prevent="save">
          <div class="card-head">
            <h2 class="card-title">{{ editing ? `Edit ${editing.name}` : `New ${tierLabel} skill` }}</h2>
          </div>
          <label class="field-group">
            <span class="field-label">Name</span>
            <input v-model="draftName" class="input mono" maxlength="128" :disabled="editing !== null" required />
          </label>
          <label class="field-group">
            <span class="field-label">SKILL.md content</span>
            <textarea
              v-model="draftContent"
              class="input mono skill-textarea"
              spellcheck="false"
              required
            ></textarea>
          </label>
          <p class="text-xs text-muted">
            Saving may ask for step-up re-authentication. The content is stored exactly as written.
          </p>
          <div v-if="formError" class="alert-error" role="alert">{{ formError }}</div>
          <div class="modal-footer">
            <button type="button" class="btn btn-ghost btn-sm" :disabled="saving" @click="closeEditor">
              Cancel
            </button>
            <button type="submit" class="btn btn-primary btn-sm" :disabled="saving">
              {{ saving ? 'Saving...' : 'Save skill' }}
            </button>
          </div>
        </form>
      </section>

      <div class="skill-list">
        <section v-if="!loading && skills.length === 0" class="card">
          <div class="empty-state">
            {{ scope === 'project' && !projectId ? 'Register a project first.' : 'No skills in this scope.' }}
          </div>
        </section>

        <section v-for="s in skills" :key="s.name" class="card skill-card">
          <div class="skill-card-head">
            <div class="skill-title-group">
              <h2 class="skill-title">{{ s.name }}</h2>
              <span
                class="nav-badge"
                :class="scope === 'main' ? 'badge-indigo' : 'badge-emerald'"
                :title="TIER_TITLE"
              >
                trust: {{ tierLabel }}
              </span>
              <span class="skill-sha mono" :title="s.sha256">sha256 {{ shortSha(s.sha256) }}</span>
            </div>
            <div class="rmm-action-row">
              <button type="button" class="btn btn-secondary btn-xs" @click="openEdit(s)">Edit</button>
              <button
                type="button"
                class="btn btn-rose btn-xs"
                @click="remove(s)"
                @blur="deleteArmed = ''"
              >
                {{ deleteArmed === s.name ? 'Confirm delete' : 'Delete' }}
              </button>
            </div>
          </div>
          <p v-if="s.description" class="skill-description">{{ s.description }}</p>
          <details class="skill-details">
            <summary>Show SKILL.md ({{ s.content.length }} chars)</summary>
            <pre class="skill-content-pre">{{ s.content }}</pre>
          </details>
        </section>
      </div>
    </template>
  </div>
</template>
