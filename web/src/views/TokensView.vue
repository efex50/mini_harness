<script setup lang="ts">
import { computed, ref, watch } from 'vue';
import SecretCard from '@/components/SecretCard.vue';
import StatusPill from '@/components/StatusPill.vue';
import { formatExpiry, formatRelativeTime, formatTimestamp } from '@/lib/format';
import { useFleetStore } from '@/stores/fleet';
import { useSessionStore } from '@/stores/session';
import { useToastsStore } from '@/stores/toasts';
import type {
  AdminLevel,
  CreateTokenOptions,
  SecretPayload,
  TokenRole,
  TokenScope,
  TokenView,
} from '@/types/api';

const fleet = useFleetStore();
const toasts = useToastsStore();
const session = useSessionStore();
const canManage = computed(() => session.isAdmin);

const name = ref('');
const role = ref<TokenRole>('worker');
const ttlSecs = ref<number>(7 * 86400);
const usesPreset = ref<'1' | '2' | '5' | '10' | 'custom' | '0'>('1');
const customMaxUses = ref<number>(3);
const allowedTagsRaw = ref('');
const requireApproval = ref(false);
const debugConfirm = ref(false);
const scopeWorkers = ref('');
const scopeActions = ref<string[]>([]);
const scopeTools = ref<string[]>([]);
const adminLevel = ref<AdminLevel>('viewer');
const SCOPE_ACTIONS = ['list', 'exec', 'tool', 'prompt', 'cancel', 'files', 'files.write'];
const SCOPE_TOOLS = ['ls', 'read', 'edit', 'shell', 'search', 'subagent', 'fleet'];
const TTL_OPTIONS: { label: string; secs: number }[] = [
  { label: '15 minutes', secs: 900 },
  { label: '1 hour', secs: 3600 },
  { label: '6 hours', secs: 21600 },
  { label: '1 day', secs: 86400 },
  { label: '7 days', secs: 7 * 86400 },
  { label: '30 days', secs: 30 * 86400 },
  { label: '90 days', secs: 90 * 86400 },
  { label: 'Unlimited / No expiry (DEBUG)', secs: 0 },
];
const creating = ref(false);
const createError = ref('');
const lastCreatedSecret = ref<SecretPayload | null>(null);
const sourceFilter = ref<'all' | 'managed' | 'cli'>('all');
const busyTokenIds = ref<Set<string>>(new Set());

const isUnlimitedUses = computed(() => role.value === 'worker' && usesPreset.value === '0');
const isUnlimitedRequest = computed(() => ttlSecs.value === 0 || isUnlimitedUses.value);

watch(isUnlimitedRequest, () => {
  debugConfirm.value = false;
});

const filteredTokens = computed(() => {
  if (sourceFilter.value === 'all') return fleet.tokens;
  return fleet.tokens.filter((t) => t.source === sourceFilter.value);
});

function resolveMaxUses(): number | null {
  if (usesPreset.value === '0') return null;
  if (usesPreset.value === 'custom') {
    const n = Math.floor(Number(customMaxUses.value));
    return Number.isFinite(n) && n >= 1 ? n : 1;
  }
  return Number(usesPreset.value);
}

async function handleCreate(): Promise<void> {
  if (!canManage.value || !name.value.trim() || creating.value) return;
  if (isUnlimitedRequest.value && !debugConfirm.value) return;

  if (role.value === 'worker' && usesPreset.value === 'custom') {
    const n = Number(customMaxUses.value);
    if (!Number.isFinite(n) || Math.floor(n) < 1) {
      createError.value = 'Custom uses limit must be an integer >= 1.';
      return;
    }
  }

  creating.value = true;
  createError.value = '';
  try {
    const opts: CreateTokenOptions = {};
    if (ttlSecs.value > 0) opts.ttl_secs = ttlSecs.value;
    if (isUnlimitedRequest.value) {
      opts.debug_unlimited = true;
    }
    if (role.value === 'worker') {
      opts.activation = true;
      const maxUses = resolveMaxUses();
      if (maxUses !== null) {
        opts.max_uses = maxUses;
      }
      const allowedTags = allowedTagsRaw.value
        .split(',')
        .map((t) => t.trim())
        .filter((t) => t.length > 0);
      if (allowedTags.length > 0) {
        opts.allowed_tags = allowedTags;
      }
      if (requireApproval.value) {
        opts.require_approval = true;
      }
    }
    if (role.value === 'ctl') {
      const workers = scopeWorkers.value
        .split(',')
        .map((w) => w.trim())
        .filter((w) => w.length > 0);
      if (workers.length > 0 || scopeActions.value.length > 0 || scopeTools.value.length > 0) {
        opts.scope = {
          workers,
          actions: [...scopeActions.value],
          tools: [...scopeTools.value],
        };
      }
    }
    if (role.value === 'admin') opts.admin_level = adminLevel.value;
    const res = await fleet.createToken(name.value, role.value, opts);
    lastCreatedSecret.value = {
      id: res.token.id,
      name: res.token.name,
      role: String(res.token.role),
      secret: res.secret,
    };
    name.value = '';
    allowedTagsRaw.value = '';
    requireApproval.value = false;
    debugConfirm.value = false;
    scopeWorkers.value = '';
    scopeActions.value = [];
    scopeTools.value = [];
  } catch (err) {
    createError.value = err instanceof Error ? err.message : 'Failed to create token';
  } finally {
    creating.value = false;
  }
}

function formatUsesSummary(tok: TokenView): string {
  const used = tok.uses_count ?? 0;
  if (tok.max_uses != null) {
    const remaining = tok.remaining_uses ?? Math.max(0, tok.max_uses - used);
    return `${used} / ${tok.max_uses} (${remaining} left)`;
  }
  return `${used} / ∞`;
}

function scopeSummary(scope: TokenScope | null | undefined): string {
  if (!scope) return '';
  const w = scope.workers.length > 0 ? scope.workers.join(', ') : 'all workers';
  const a = scope.actions.length > 0 ? scope.actions.join(', ') : 'all actions';
  const t = scope.tools && scope.tools.length > 0 ? ` / tools: ${scope.tools.join(', ')}` : '';
  return `${w} / ${a}${t}`;
}

async function handleTokenAction(
  id: string,
  action: 'freeze' | 'unfreeze' | 'revoke'
): Promise<void> {
  if (!canManage.value || busyTokenIds.value.has(id)) return;
  busyTokenIds.value = new Set(busyTokenIds.value).add(id);
  try {
    if (action === 'freeze') await fleet.freezeToken(id);
    else if (action === 'unfreeze') await fleet.unfreezeToken(id);
    else await fleet.revokeToken(id);
  } catch (err) {
    const msg = err instanceof Error ? err.message : `Failed to ${action} token`;
    toasts.pushToast(`Token ${action} failed`, msg, 'error');
  } finally {
    const next = new Set(busyTokenIds.value);
    next.delete(id);
    busyTokenIds.value = next;
  }
}
</script>

<template>
  <div class="page-container">
    <header class="page-header">
      <div>
        <h1 class="page-title">Tokens</h1>
        <p class="page-subtitle">Issue, freeze, unfreeze, and revoke worker, client, controller, and admin-panel tokens.</p>
        <p v-if="!canManage" class="perm-note">
          Read-only: your {{ session.level ?? 'current' }} role cannot manage tokens (requires admin).
        </p>
      </div>
      <div class="page-actions">
        <button
          type="button"
          class="btn btn-secondary btn-sm"
          :disabled="fleet.loading"
          @click="fleet.refreshAll()"
        >
          {{ fleet.loading ? 'Refreshing...' : 'Refresh' }}
        </button>
      </div>
    </header>

    <section v-if="canManage" class="card">
      <div class="card-head">
        <h2 class="card-title">Create Token</h2>
      </div>
      <form class="create-token-form" @submit.prevent="handleCreate">
        <div class="field-group field-grow">
          <label class="field-label" for="token-name-input">Name</label>
          <input
            id="token-name-input"
            v-model="name"
            type="text"
            class="input"
            placeholder="e.g. gpu-worker-01"
            required
          />
        </div>
        <div class="field-group">
          <label class="field-label" for="token-role-select">Role</label>
          <select id="token-role-select" v-model="role" class="select">
            <option value="worker">worker</option>
            <option value="client">client</option>
            <option value="ctl">ctl</option>
            <option value="admin">admin panel</option>
          </select>
        </div>
        <div v-if="role === 'admin'" class="field-group">
          <label class="field-label" for="token-admin-level">Admin level</label>
          <select id="token-admin-level" v-model="adminLevel" class="select">
            <option value="viewer">viewer (read-only)</option>
            <option value="operator">operator (+ agent, disconnect)</option>
            <option value="admin">admin (everything)</option>
          </select>
        </div>
        <div class="field-group">
          <label class="field-label" for="token-ttl-select">Expires</label>
          <select id="token-ttl-select" v-model.number="ttlSecs" class="select">
            <option v-for="o in TTL_OPTIONS" :key="o.secs" :value="o.secs">{{ o.label }}</option>
          </select>
        </div>
        <div v-if="role === 'worker'" class="field-group">
          <label class="field-label" for="token-uses-select">Uses limit</label>
          <select id="token-uses-select" v-model="usesPreset" class="select">
            <option value="1">1 use</option>
            <option value="2">2 uses</option>
            <option value="5">5 uses</option>
            <option value="10">10 uses</option>
            <option value="custom">Custom</option>
            <option value="0">Unlimited uses (DEBUG)</option>
          </select>
        </div>
        <div v-if="role === 'worker' && usesPreset === 'custom'" class="field-group">
          <label class="field-label" for="token-custom-uses">Custom uses</label>
          <input
            id="token-custom-uses"
            v-model.number="customMaxUses"
            type="number"
            class="input"
            min="1"
            step="1"
            style="width: 110px"
            required
          />
        </div>
        <div v-if="role === 'worker'" class="field-group field-grow">
          <label class="field-label" for="token-allowed-tags">Allowed tags (comma-separated)</label>
          <input
            id="token-allowed-tags"
            v-model="allowedTagsRaw"
            type="text"
            class="input"
            placeholder="optional, e.g. prod, gpu, linux"
          />
        </div>
        <div v-if="role === 'worker'" class="field-group field-submit">
          <label class="files-checkbox-label text-xs">
            <input v-model="requireApproval" type="checkbox" />
            <span>Require admin approval on activation</span>
          </label>
        </div>
        <div v-if="role === 'ctl'" class="field-group field-grow">
          <label class="field-label" for="token-scope-workers">Scope: workers</label>
          <input
            id="token-scope-workers"
            v-model="scopeWorkers"
            type="text"
            class="input"
            placeholder="comma-separated, e.g. tag:web, w-1 (empty = all)"
          />
        </div>
        <div v-if="role === 'ctl'" class="field-group">
          <span class="field-label">Scope: actions (none checked = all)</span>
          <div class="action-row">
            <label v-for="a in SCOPE_ACTIONS" :key="a" class="text-xs">
              <input v-model="scopeActions" type="checkbox" :value="a" /> {{ a }}
              <span v-if="a === 'prompt'" class="perm-warning" data-testid="prompt-warning">
                Warning: the worker's agent can use shell/edit tools, so prompt effectively
                implies exec-level power on those workers.
              </span>
            </label>
          </div>
        </div>
        <div v-if="role === 'ctl'" class="field-group">
          <span class="field-label">
            Scope: tools for fleet/tool (none checked = all; shell also needs exec)
          </span>
          <div class="action-row">
            <label v-for="t in SCOPE_TOOLS" :key="t" class="text-xs">
              <input v-model="scopeTools" type="checkbox" :value="t" /> {{ t }}
            </label>
          </div>
        </div>
        <div class="field-group field-submit">
          <button
            type="submit"
            class="btn btn-primary"
            :disabled="creating || !name.trim() || (isUnlimitedRequest && !debugConfirm)"
          >
            {{ creating ? 'Creating...' : 'Create Token' }}
          </button>
        </div>
        <div
          v-if="isUnlimitedRequest"
          class="debug-confirm-box"
          data-testid="debug-unlimited-warning"
        >
          <div class="debug-confirm-title">DEBUG / Unlimited Token Warning</div>
          <p style="margin: 0">
            Unlimited tokens bypass expiry and/or activation usage limits and can only be created manually as DEBUG tokens.
          </p>
          <label class="debug-confirm-label">
            <input v-model="debugConfirm" type="checkbox" />
            <span>DEBUG / unlimited token: I understand the risk and accept responsibility (sorumluluk bende)</span>
          </label>
        </div>
      </form>

      <div v-if="createError" class="alert-error">{{ createError }}</div>

      <div v-if="lastCreatedSecret" class="created-secret-wrap">
        <SecretCard
          :id="lastCreatedSecret.id"
          :name="lastCreatedSecret.name"
          :role="lastCreatedSecret.role"
          :secret="lastCreatedSecret.secret"
        />
      </div>
    </section>

    <div class="toolbar-row">
      <div class="filter-tabs" role="tablist" aria-label="Filter tokens by source">
        <button
          type="button"
          class="tab-btn"
          :class="{ 'tab-btn-active': sourceFilter === 'all' }"
          @click="sourceFilter = 'all'"
        >
          All ({{ fleet.tokens.length }})
        </button>
        <button
          type="button"
          class="tab-btn"
          :class="{ 'tab-btn-active': sourceFilter === 'managed' }"
          @click="sourceFilter = 'managed'"
        >
          Managed
        </button>
        <button
          type="button"
          class="tab-btn"
          :class="{ 'tab-btn-active': sourceFilter === 'cli' }"
          @click="sourceFilter = 'cli'"
        >
          CLI
        </button>
      </div>
    </div>

    <section class="card">
      <div v-if="filteredTokens.length === 0" class="empty-state">
        No tokens found.
      </div>
      <div v-else class="table-wrap">
        <table class="data-table">
          <thead>
            <tr>
              <th>Token</th>
              <th>Role / Source</th>
              <th>Status</th>
              <th>Expires</th>
              <th>Used By</th>
              <th>Last Used</th>
              <th>Created</th>
              <th class="col-actions">Actions</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="tok in filteredTokens" :key="tok.id">
              <td>
                <div class="cell-primary">{{ tok.name }}</div>
                <div class="cell-sub mono">{{ tok.id }}</div>
              </td>
              <td>
                <span class="badge-subtle">{{ tok.role }}</span>
                <span v-if="tok.admin_level" class="badge-subtle role-badge">{{ tok.admin_level }}</span>
                <span v-if="tok.activation" class="badge-subtle badge-indigo role-badge">activation</span>
                <span v-if="tok.reactivate_worker_id" class="badge-subtle badge-amber role-badge">reactivation</span>
                <span v-if="tok.enroll" class="badge-subtle badge-amber role-badge">enrollment</span>
                <span
                  v-if="tok.debug_unlimited"
                  class="badge-debug role-badge"
                  data-testid="debug-unlimited-badge"
                >
                  DEBUG / unlimited
                </span>
                <div class="cell-sub">{{ tok.source }}</div>
                <div v-if="tok.reactivate_worker_id" class="cell-sub mono">
                  for {{ tok.reactivate_worker_id }}
                </div>
                <div v-if="tok.allowed_tags && tok.allowed_tags.length > 0" class="tag-list" style="margin-top: 4px">
                  <span v-for="tag in tok.allowed_tags" :key="tag" class="tag-chip">{{ tag }}</span>
                </div>
              </td>
              <td>
                <StatusPill :status="tok.status" />
                <div v-if="tok.scope" class="cell-sub" :title="scopeSummary(tok.scope)">
                  Scope: {{ scopeSummary(tok.scope) }}
                </div>
              </td>
              <td>
                <span :class="{ 'text-danger': tok.expired }" class="text-sm">
                  {{ formatExpiry(tok.expires_at) }}
                </span>
              </td>
              <td>
                <div
                  v-if="tok.activation || tok.max_uses != null"
                  class="cell-sub mono"
                  :class="{ 'text-danger': tok.exhausted }"
                  :data-testid="`token-uses-${tok.id}`"
                >
                  Uses: {{ formatUsesSummary(tok) }}
                </div>
                <div v-if="tok.enroll" class="cell-sub enroll-binding">
                  <span v-if="tok.bound_worker">
                    bound to <span class="mono">{{ tok.bound_worker }}</span>
                  </span>
                  <span v-else class="text-muted">unused</span>
                </div>
                <div v-if="tok.connected_ids.length > 0" class="tag-list">
                  <span v-for="cid in tok.connected_ids" :key="cid" class="tag-chip mono">
                    {{ cid }}
                  </span>
                </div>
                <span v-else-if="!tok.enroll && !tok.activation && tok.max_uses == null || tok.active_connections > 0" class="text-muted text-xs">
                  {{ tok.active_connections > 0 ? `${tok.active_connections} active` : 'Idle' }}
                </span>
              </td>
              <td>
                <div class="text-sm">{{ formatRelativeTime(tok.last_used_at) }}</div>
                <div v-if="tok.last_used_peer" class="cell-sub mono">{{ tok.last_used_peer }}</div>
              </td>
              <td class="text-xs text-muted">{{ formatTimestamp(tok.created_at) }}</td>
              <td class="col-actions">
                <div v-if="!canManage" class="text-xs text-muted">Admin only</div>
                <div v-else class="action-row">
                  <button
                    v-if="tok.status === 'active'"
                    type="button"
                    class="btn btn-amber btn-xs"
                    :disabled="busyTokenIds.has(tok.id)"
                    @click="handleTokenAction(tok.id, 'freeze')"
                  >
                    Freeze
                  </button>
                  <button
                    v-if="tok.status === 'frozen'"
                    type="button"
                    class="btn btn-emerald btn-xs"
                    :disabled="busyTokenIds.has(tok.id)"
                    @click="handleTokenAction(tok.id, 'unfreeze')"
                  >
                    Unfreeze
                  </button>
                  <button
                    v-if="tok.status !== 'revoked'"
                    type="button"
                    class="btn btn-rose btn-xs"
                    :disabled="busyTokenIds.has(tok.id)"
                    @click="handleTokenAction(tok.id, 'revoke')"
                  >
                    Revoke
                  </button>
                  <span v-else class="text-xs text-muted">Revoked</span>
                </div>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </section>
  </div>
</template>
