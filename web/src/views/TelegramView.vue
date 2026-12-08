<script setup lang="ts">
import { computed, onMounted, ref } from 'vue';
import StatusPill from '@/components/StatusPill.vue';
import { apiGetTelegram, apiTestTelegram, apiUpdateTelegram } from '@/api/http';
import { ALERT_EVENT_KINDS } from '@/stores/notifications';
import { useSessionStore } from '@/stores/session';
import { useToastsStore } from '@/stores/toasts';
import type {
  TelegramChatRole,
  TelegramChatRule,
  TelegramStatusResponse,
  TelegramUserRule,
} from '@/types/api';

interface EditableUser {
  uid: number;
  idText: string;
  name: string;
}

interface EditableChat {
  uid: number;
  idText: string;
  threadIdText: string;
  role: TelegramChatRole;
  usersText: string;
  events: string[];
  approvals: boolean;
}

const session = useSessionStore();
const toasts = useToastsStore();

const loading = ref(false);
const saving = ref(false);
const testing = ref(false);
const error = ref('');
const saveError = ref('');
const testResult = ref<{ ok: boolean; text: string } | null>(null);

const status = ref<TelegramStatusResponse | null>(null);

// Editable form state
const formEnabled = ref(false);
const formMaxSessions = ref(2);
const formApprovalTtl = ref(120);
const formUsers = ref<EditableUser[]>([]);
const formChats = ref<EditableChat[]>([]);
const testChatIdText = ref('');

let rowUid = 0;

function hydrateForm(doc: TelegramStatusResponse): void {
  formEnabled.value = doc.enabled;
  formMaxSessions.value = doc.max_sessions;
  formApprovalTtl.value = doc.approval_ttl_secs;
  formUsers.value = doc.users.map((u) => ({
    uid: ++rowUid,
    idText: String(u.id),
    name: u.name,
  }));
  formChats.value = doc.chats.map((c) => ({
    uid: ++rowUid,
    idText: String(c.id),
    threadIdText: c.thread_id !== null && c.thread_id !== undefined ? String(c.thread_id) : '',
    role: c.role,
    usersText: c.users.join(', '),
    events: [...c.events],
    approvals: c.role === 'notify' ? false : Boolean(c.approvals),
  }));
}

const configuredChatsForTest = computed(() => status.value?.chats ?? []);

async function loadTelegram(): Promise<void> {
  if (!session.isAdmin || loading.value) return;
  loading.value = true;
  error.value = '';
  try {
    const res = await apiGetTelegram();
    status.value = res;
    hydrateForm(res);
  } catch (err) {
    const msg = err instanceof Error ? err.message : 'Failed to load Telegram status';
    error.value = msg;
    toasts.pushToast('Telegram load failed', msg, 'error');
  } finally {
    loading.value = false;
  }
}

function addUser(): void {
  formUsers.value.push({ uid: ++rowUid, idText: '', name: '' });
}

function removeUser(uid: number): void {
  formUsers.value = formUsers.value.filter((u) => u.uid !== uid);
}

function addChat(): void {
  formChats.value.push({
    uid: ++rowUid,
    idText: '',
    threadIdText: '',
    role: 'notify',
    usersText: '',
    events: [],
    approvals: false,
  });
}

function removeChat(uid: number): void {
  formChats.value = formChats.value.filter((c) => c.uid !== uid);
}

function onChatRoleChange(chat: EditableChat): void {
  if (chat.role === 'notify') {
    chat.approvals = false;
  }
}

function toggleChatEvent(chat: EditableChat, eventName: string): void {
  if (chat.events.includes(eventName)) {
    chat.events = chat.events.filter((e) => e !== eventName);
  } else {
    chat.events = [...chat.events, eventName];
  }
}

function parseIntStrict(raw: string): number | null {
  const s = raw.trim();
  if (!/^-?\d+$/.test(s)) return null;
  const n = Number(s);
  return Number.isSafeInteger(n) ? n : null;
}

function buildPayload():
  | {
      ok: true;
      users: TelegramUserRule[];
      chats: TelegramChatRule[];
    }
  | { ok: false; error: string } {
  const users: TelegramUserRule[] = [];
  for (let i = 0; i < formUsers.value.length; i += 1) {
    const u = formUsers.value[i];
    const id = parseIntStrict(u.idText);
    if (id === null || id <= 0) {
      return { ok: false, error: `User row #${i + 1}: ID must be a positive integer.` };
    }
    const name = u.name.trim();
    if (!name) {
      return { ok: false, error: `User row #${i + 1}: name is required.` };
    }
    users.push({ id, name });
  }

  const chats: TelegramChatRule[] = [];
  for (let i = 0; i < formChats.value.length; i += 1) {
    const c = formChats.value[i];
    const id = parseIntStrict(c.idText);
    if (id === null || id === 0) {
      return { ok: false, error: `Chat row #${i + 1}: chat ID must be a non-zero integer.` };
    }
    let threadId: number | null = null;
    if (c.threadIdText.trim()) {
      const parsedThread = parseIntStrict(c.threadIdText);
      if (parsedThread === null) {
        return { ok: false, error: `Chat row #${i + 1}: thread_id must be an integer.` };
      }
      threadId = parsedThread;
    }

    const userIds: number[] = [];
    if (c.usersText.trim()) {
      for (const part of c.usersText.split(/[,\s]+/).filter(Boolean)) {
        const uid = parseIntStrict(part);
        if (uid === null || uid <= 0) {
          return {
            ok: false,
            error: `Chat row #${i + 1}: invalid user ID "${part}" (must be positive integers).`,
          };
        }
        if (!userIds.includes(uid)) userIds.push(uid);
      }
    }

    if (c.role === 'admin' && id < 0 && userIds.length === 0) {
      return {
        ok: false,
        error: `Chat row #${i + 1}: Admin group/supergroup chats (negative ID) must specify at least one allowed user ID.`,
      };
    }

    const rule: TelegramChatRule = {
      id,
      role: c.role,
      users: userIds,
      events: [...c.events],
      approvals: c.role === 'notify' ? false : Boolean(c.approvals),
    };
    if (threadId !== null) {
      rule.thread_id = threadId;
    }
    chats.push(rule);
  }

  return { ok: true, users, chats };
}

async function handleSave(): Promise<void> {
  if (saving.value) return;
  saveError.value = '';

  const parsed = buildPayload();
  if (!parsed.ok) {
    saveError.value = parsed.error;
    return;
  }

  saving.value = true;
  try {
    const updated = await apiUpdateTelegram({
      enabled: formEnabled.value,
      max_sessions: Number(formMaxSessions.value),
      approval_ttl_secs: Number(formApprovalTtl.value),
      users: parsed.users,
      chats: parsed.chats,
    });
    status.value = updated;
    hydrateForm(updated);
    toasts.pushToast('Telegram configuration saved', 'Settings updated live.', 'success');
  } catch (err) {
    const msg = err instanceof Error ? err.message : 'Failed to save Telegram configuration';
    saveError.value = msg;
    toasts.pushToast('Telegram save failed', msg, 'error');
  } finally {
    saving.value = false;
  }
}

function handleResetForm(): void {
  saveError.value = '';
  if (status.value) {
    hydrateForm(status.value);
  }
}

async function handleSendTest(): Promise<void> {
  if (testing.value) return;
  testResult.value = null;

  let chatId: number | undefined;
  if (testChatIdText.value.trim()) {
    const parsed = parseIntStrict(testChatIdText.value);
    if (parsed === null || parsed === 0) {
      testResult.value = { ok: false, text: 'Target chat_id must be a valid non-zero integer.' };
      return;
    }
    chatId = parsed;
  }

  testing.value = true;
  try {
    const res = await apiTestTelegram(chatId !== undefined ? { chat_id: chatId } : {});
    const targets = res.sent_to.length ? res.sent_to.join(', ') : 'none';
    testResult.value = {
      ok: true,
      text: `Test alert delivered to chat(s): ${targets}`,
    };
    toasts.pushToast('Telegram test alert sent', `Delivered to ${targets}`, 'success');
    void loadTelegram();
  } catch (err) {
    const msg = err instanceof Error ? err.message : 'Failed to send test alert';
    testResult.value = { ok: false, text: msg };
    toasts.pushToast('Telegram test failed', msg, 'error');
  } finally {
    testing.value = false;
  }
}

onMounted(() => {
  if (session.isAdmin) {
    void loadTelegram();
  }
});
</script>

<template>
  <div class="page-container">
    <header class="page-header">
      <div>
        <h1 class="page-title">Telegram Bot</h1>
        <p class="page-subtitle">
          Outbound fleet alerts, interactive approvals, and allowlisted admin chat configuration.
        </p>
      </div>
      <div class="page-actions">
        <button
          v-if="session.isAdmin"
          type="button"
          class="btn btn-secondary btn-sm"
          :disabled="loading"
          @click="loadTelegram"
        >
          {{ loading ? 'Loading...' : 'Refresh' }}
        </button>
      </div>
    </header>

    <section v-if="!session.isAdmin" class="card">
      <div class="empty-state">
        Admin privileges are required to view or modify Telegram bot settings.
      </div>
    </section>

    <template v-else>
      <div v-if="error" class="alert-error" role="alert">
        {{ error }}
      </div>

      <!-- Status Header & Metrics -->
      <section v-if="status" class="card">
        <div class="card-head">
          <div class="tg-status-badges">
            <h2 class="card-title">Bridge Status</h2>
            <StatusPill :status="status.enabled ? 'active' : 'offline'" :label="status.enabled ? 'Enabled' : 'Disabled'" />
            <span class="nav-badge badge-indigo mono">mode: {{ status.mode }}</span>
            <span
              class="nav-badge mono"
              :class="status.token_configured ? 'badge-emerald' : 'badge-amber'"
            >
              token: {{ status.token_configured ? 'configured' : 'not configured' }}
            </span>
            <span class="nav-badge mono">source: {{ status.source }}</span>
            <span v-if="status.bot_username" class="nav-badge badge-emerald mono">
              {{ status.bot_username }}
            </span>
          </div>
        </div>

        <p class="text-xs text-muted tg-secret-note">
          Bot tokens and webhook secrets are loaded strictly from server environment variables or private secret files and are never exposed or editable in the web UI.
        </p>

        <div class="tg-metrics-grid">
          <div class="tg-metric">
            <span class="tg-metric-label">Updates Received</span>
            <span class="tg-metric-val mono">{{ status.metrics.updates_received }}</span>
          </div>
          <div class="tg-metric">
            <span class="tg-metric-label">Updates Denied</span>
            <span class="tg-metric-val mono" :class="{ 'text-rose': status.metrics.updates_denied > 0 }">
              {{ status.metrics.updates_denied }}
            </span>
          </div>
          <div class="tg-metric">
            <span class="tg-metric-label">Messages Sent</span>
            <span class="tg-metric-val mono">{{ status.metrics.messages_sent }}</span>
          </div>
          <div class="tg-metric">
            <span class="tg-metric-label">Alerts Emitted</span>
            <span class="tg-metric-val mono">{{ status.metrics.alerts_emitted }}</span>
          </div>
          <div class="tg-metric">
            <span class="tg-metric-label">Alerts Coalesced</span>
            <span class="tg-metric-val mono">{{ status.metrics.alerts_coalesced }}</span>
          </div>
          <div class="tg-metric">
            <span class="tg-metric-label">Rate Limits (429)</span>
            <span class="tg-metric-val mono" :class="{ 'text-amber': status.metrics.rate_limits_429 > 0 }">
              {{ status.metrics.rate_limits_429 }}
            </span>
          </div>
          <div class="tg-metric">
            <span class="tg-metric-label">Conflicts (409)</span>
            <span class="tg-metric-val mono" :class="{ 'text-amber': status.metrics.conflicts_409 > 0 }">
              {{ status.metrics.conflicts_409 }}
            </span>
          </div>
          <div class="tg-metric">
            <span class="tg-metric-label">Poll Errors</span>
            <span class="tg-metric-val mono" :class="{ 'text-rose': status.metrics.poll_errors > 0 }">
              {{ status.metrics.poll_errors }}
            </span>
          </div>
          <div class="tg-metric">
            <span class="tg-metric-label">Webhook Accepted</span>
            <span class="tg-metric-val mono">{{ status.metrics.webhook_accepted }}</span>
          </div>
          <div class="tg-metric">
            <span class="tg-metric-label">Webhook Denied</span>
            <span class="tg-metric-val mono" :class="{ 'text-rose': status.metrics.webhook_denied > 0 }">
              {{ status.metrics.webhook_denied }}
            </span>
          </div>
          <div class="tg-metric">
            <span class="tg-metric-label">Active Sessions</span>
            <span class="tg-metric-val mono">{{ status.metrics.active_sessions }}</span>
          </div>
          <div class="tg-metric">
            <span class="tg-metric-label">Pending Interactions</span>
            <span class="tg-metric-val mono">{{ status.metrics.pending_interactions }}</span>
          </div>
        </div>
      </section>

      <!-- Test Alert Card -->
      <section v-if="status" class="card">
        <div class="card-head">
          <h2 class="card-title">Send Test Alert</h2>
        </div>
        <form class="tg-test-form" @submit.prevent="handleSendTest">
          <div class="field-group field-grow">
            <label class="field-label" for="tg-test-chat-select">Target chat (optional)</label>
            <select
              id="tg-test-chat-select"
              v-model="testChatIdText"
              class="select"
              :disabled="testing || !status.token_configured"
            >
              <option value="">All configured chats ({{ configuredChatsForTest.length }})</option>
              <option
                v-for="chat in configuredChatsForTest"
                :key="`${chat.id}-${chat.thread_id ?? 'main'}`"
                :value="String(chat.id)"
              >
                {{ chat.id }}{{ chat.thread_id ? ` (thread ${chat.thread_id})` : '' }} · {{ chat.role }}
              </option>
            </select>
          </div>
          <div class="field-group field-submit">
            <button
              type="submit"
              class="btn btn-secondary btn-sm"
              :disabled="testing || !status.token_configured || configuredChatsForTest.length === 0"
            >
              {{ testing ? 'Sending...' : 'Send Test Alert' }}
            </button>
          </div>
        </form>
        <div
          v-if="testResult"
          class="tg-test-feedback text-xs"
          :class="testResult.ok ? 'alert-success' : 'alert-error'"
          role="status"
        >
          {{ testResult.text }}
        </div>
      </section>

      <!-- Editable Runtime Config -->
      <section v-if="status" class="card">
        <form class="tg-config-form" @submit.prevent="handleSave">
          <div class="card-head">
            <h2 class="card-title">Runtime Configuration</h2>
            <div class="rmm-action-row">
              <button
                type="button"
                class="btn btn-ghost btn-sm"
                :disabled="saving"
                @click="handleResetForm"
              >
                Reset
              </button>
              <button type="submit" class="btn btn-primary btn-sm" :disabled="saving">
                {{ saving ? 'Saving...' : 'Save configuration' }}
              </button>
            </div>
          </div>

          <div v-if="saveError" class="alert-error" role="alert">
            {{ saveError }}
          </div>

          <div class="tg-general-grid">
            <label class="files-checkbox-label text-sm">
              <input
                v-model="formEnabled"
                type="checkbox"
                :disabled="!status.token_configured && !formEnabled"
              />
              <span>
                Enable Telegram bridge
                <span v-if="!status.token_configured" class="text-xs text-muted">
                  (configure a bot token on the server first)
                </span>
              </span>
            </label>

            <div class="field-group">
              <label class="field-label" for="tg-max-sessions">Max concurrent sessions (1–16)</label>
              <input
                id="tg-max-sessions"
                v-model.number="formMaxSessions"
                type="number"
                min="1"
                max="16"
                class="input"
                required
              />
            </div>

            <div class="field-group">
              <label class="field-label" for="tg-approval-ttl">Approval TTL (seconds, 10–3600)</label>
              <input
                id="tg-approval-ttl"
                v-model.number="formApprovalTtl"
                type="number"
                min="10"
                max="3600"
                class="input"
                required
              />
            </div>
          </div>

          <!-- Allowlisted Users -->
          <div class="tg-section">
            <div class="tg-section-head">
              <div>
                <h3 class="tg-section-title">Allowlisted Users ({{ formUsers.length }})</h3>
                <p class="text-xs text-muted">Telegram numeric user IDs authorized to interact with Admin chats.</p>
              </div>
              <button type="button" class="btn btn-secondary btn-xs" @click="addUser">
                + Add user
              </button>
            </div>

            <div v-if="formUsers.length === 0" class="text-xs text-muted">
              No allowlisted users configured.
            </div>
            <div v-else class="tg-list">
              <div v-for="user in formUsers" :key="user.uid" class="tg-user-row">
                <input
                  v-model="user.idText"
                  type="text"
                  inputmode="numeric"
                  class="input mono"
                  placeholder="Telegram User ID (e.g. 123456789)"
                  aria-label="Telegram user ID"
                />
                <input
                  v-model="user.name"
                  type="text"
                  class="input"
                  placeholder="Display name (e.g. alice)"
                  aria-label="Telegram user name"
                />
                <button
                  type="button"
                  class="btn btn-rose btn-xs"
                  @click="removeUser(user.uid)"
                >
                  Remove
                </button>
              </div>
            </div>
          </div>

          <!-- Allowlisted Chats -->
          <div class="tg-section">
            <div class="tg-section-head">
              <div>
                <h3 class="tg-section-title">Allowlisted Chats ({{ formChats.length }})</h3>
                <p class="text-xs text-muted">
                  Use positive IDs for direct messages and negative IDs for groups/supergroups. Notify chats are outbound-only and never allow approvals.
                </p>
              </div>
              <button type="button" class="btn btn-secondary btn-xs" @click="addChat">
                + Add chat
              </button>
            </div>

            <div v-if="formChats.length === 0" class="text-xs text-muted">
              No allowlisted chats configured.
            </div>
            <div v-else class="tg-chat-list">
              <div v-for="chat in formChats" :key="chat.uid" class="tg-chat-card">
                <div class="tg-chat-grid">
                  <div class="field-group">
                    <label class="field-label">Chat ID</label>
                    <input
                      v-model="chat.idText"
                      type="text"
                      inputmode="numeric"
                      class="input mono"
                      placeholder="-1001234567890"
                    />
                  </div>
                  <div class="field-group">
                    <label class="field-label">Thread ID (optional)</label>
                    <input
                      v-model="chat.threadIdText"
                      type="text"
                      inputmode="numeric"
                      class="input mono"
                      placeholder="Forum topic ID"
                    />
                  </div>
                  <div class="field-group">
                    <label class="field-label">Role</label>
                    <select
                      v-model="chat.role"
                      class="select"
                      @change="onChatRoleChange(chat)"
                    >
                      <option value="notify">notify (alerts only)</option>
                      <option value="admin">admin (interactive)</option>
                    </select>
                  </div>
                  <div class="field-group">
                    <label class="field-label">Allowed User IDs</label>
                    <input
                      v-model="chat.usersText"
                      type="text"
                      class="input mono"
                      :disabled="chat.role === 'notify'"
                      placeholder="Comma-separated IDs (required for admin groups)"
                    />
                  </div>
                </div>

                <div class="tg-chat-events">
                  <span class="field-label">
                    Subscribed events
                    <span class="text-xs text-muted">(leave all unchecked for all events)</span>
                  </span>
                  <div class="tg-events-grid">
                    <label
                      v-for="ev in ALERT_EVENT_KINDS"
                      :key="ev.kind"
                      class="files-checkbox-label text-xs"
                    >
                      <input
                        type="checkbox"
                        :checked="chat.events.includes(ev.kind)"
                        @change="toggleChatEvent(chat, ev.kind)"
                      />
                      <span class="mono">{{ ev.kind }}</span>
                    </label>
                  </div>
                </div>

                <div class="tg-chat-footer">
                  <label class="files-checkbox-label text-xs">
                    <input
                      v-model="chat.approvals"
                      type="checkbox"
                      :disabled="chat.role === 'notify'"
                    />
                    <span>
                      Allow interactive approval buttons
                      <span v-if="chat.role === 'notify'" class="text-muted">(disabled for notify role)</span>
                    </span>
                  </label>
                  <button
                    type="button"
                    class="btn btn-rose btn-xs"
                    @click="removeChat(chat.uid)"
                  >
                    Remove chat
                  </button>
                </div>
              </div>
            </div>
          </div>
        </form>
      </section>
    </template>
  </div>
</template>
