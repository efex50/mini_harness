<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref } from 'vue';
import { RouterLink, useRoute } from 'vue-router';
import CommandPalette from '@/components/CommandPalette.vue';
import { formatRelativeTime, formatTimestamp } from '@/lib/format';
import { useAgentStore } from '@/stores/agent';
import { useBulkExecStore } from '@/stores/bulkExec';
import { useFleetStore } from '@/stores/fleet';
import { ALERT_EVENT_KINDS, useNotificationsStore } from '@/stores/notifications';
import { useSessionStore } from '@/stores/session';
import { useToastsStore } from '@/stores/toasts';

const route = useRoute();
const session = useSessionStore();
const fleet = useFleetStore();
const agent = useAgentStore();
const bulkExec = useBulkExecStore();
const notifications = useNotificationsStore();
const toasts = useToastsStore();

const mobileMenuOpen = ref(false);
const alertsTrayOpen = ref(false);
const alertsTrayRef = ref<HTMLElement | null>(null);
const nowMs = ref(Date.now());
let verifiedTimer: number | null = null;

function handleDocumentClick(event: MouseEvent): void {
  if (!alertsTrayOpen.value) return;
  const target = event.target as Node | null;
  if (alertsTrayRef.value && target && !alertsTrayRef.value.contains(target)) {
    alertsTrayOpen.value = false;
  }
}

function handleDocumentKeydown(event: KeyboardEvent): void {
  if (event.key === 'Escape' && alertsTrayOpen.value) {
    alertsTrayOpen.value = false;
  }
}

onMounted(() => {
  verifiedTimer = window.setInterval(() => {
    nowMs.value = Date.now();
  }, 15_000);
  window.addEventListener('click', handleDocumentClick);
  window.addEventListener('keydown', handleDocumentKeydown);
});

onBeforeUnmount(() => {
  if (verifiedTimer !== null) window.clearInterval(verifiedTimer);
  window.removeEventListener('click', handleDocumentClick);
  window.removeEventListener('keydown', handleDocumentKeydown);
});

const verifiedLabel = computed(() => {
  const secs = session.stepUpRemainingSecs(nowMs.value);
  if (secs <= 0) return '';
  return `${Math.max(1, Math.ceil(secs / 60))}m`;
});

const totalTokens = computed(
  () => fleet.overview.tokens_active + fleet.overview.tokens_frozen
);

const pendingApprovalCount = computed(() => agent.pendingApprovals.length);

const notifButtonLabel = computed(() => {
  if (!notifications.isSupported) return 'Alerts unavailable';
  if (notifications.permission === 'denied') return 'Alerts blocked';
  if (notifications.enabled) return 'Alerts on';
  return 'Enable alerts';
});

function closeMobileMenu(): void {
  mobileMenuOpen.value = false;
}

function toggleAlertsTray(): void {
  alertsTrayOpen.value = !alertsTrayOpen.value;
  if (alertsTrayOpen.value) {
    notifications.syncPermission();
    notifications.markAllRead();
  }
}

async function handleToggleBrowserNotifications(): Promise<void> {
  if (!notifications.isSupported) {
    toasts.pushToast('Notifications unavailable', 'This browser does not support desktop notifications.', 'warning');
    return;
  }
  const active = await notifications.toggleEnabled();
  if (active) {
    toasts.pushToast('Browser notifications enabled', 'Fleet alerts will notify you.', 'success', 3500);
  } else if (notifications.permission === 'denied') {
    toasts.pushToast(
      'Notification permission blocked',
      'Allow notifications for this site in your browser settings.',
      'warning'
    );
  } else {
    toasts.pushToast('Browser notifications paused', 'Desktop alerts disabled.', 'info', 3000);
  }
}

async function handleLogout(): Promise<void> {
  alertsTrayOpen.value = false;
  notifications.clearRecent();
  fleet.reset();
  agent.clearLocal();
  bulkExec.reset();
  await session.logout();
}
</script>

<template>
  <div class="app-layout">
    <CommandPalette />
    <aside class="sidebar" :class="{ 'sidebar-open': mobileMenuOpen }">
      <div class="sidebar-brand">
        <div class="brand-logo" aria-hidden="true">MH</div>
        <div class="brand-text">
          <span class="brand-name">mini-harness</span>
          <span class="brand-sub">
            Fleet &amp; Agent Admin
            <span
              v-if="session.level"
              class="badge-subtle role-badge"
              :title="session.tokenName ? `Signed in as ${session.tokenName}` : 'Admin level'"
              data-testid="admin-level"
            >{{ session.level }}</span>
            <span
              v-if="verifiedLabel"
              class="badge-subtle verified-badge"
              title="Step-up verification active"
              data-testid="step-up-verified"
            >verified {{ verifiedLabel }}</span>
          </span>
        </div>
        <button
          type="button"
          class="mobile-close-btn"
          aria-label="Close navigation"
          @click="closeMobileMenu"
        >
          &times;
        </button>
      </div>

      <nav class="sidebar-nav" aria-label="Primary navigation">
        <RouterLink to="/" class="nav-item" active-class="nav-item-active" @click="closeMobileMenu">
          <svg class="nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
            <rect x="3" y="3" width="7" height="7" rx="1" />
            <rect x="14" y="3" width="7" height="7" rx="1" />
            <rect x="3" y="14" width="7" height="7" rx="1" />
            <rect x="14" y="14" width="7" height="7" rx="1" />
          </svg>
          <span class="nav-label">Dashboard</span>
        </RouterLink>

        <RouterLink
          to="/connections"
          class="nav-item"
          active-class="nav-item-active"
          @click="closeMobileMenu"
        >
          <svg class="nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
            <circle cx="6" cy="6" r="3" />
            <circle cx="18" cy="6" r="3" />
            <circle cx="12" cy="18" r="3" />
            <path d="M8.5 7.5 11 15.5M15.5 7.5 13 15.5" />
          </svg>
          <span class="nav-label">Connections</span>
          <span class="nav-badges">
            <span class="nav-badge badge-emerald" title="Workers">{{ fleet.overview.workers }}W</span>
            <span class="nav-badge badge-indigo" title="Clients">{{ fleet.overview.clients }}C</span>
          </span>
        </RouterLink>

        <RouterLink
          to="/workers"
          class="nav-item"
          active-class="nav-item-active"
          @click="closeMobileMenu"
        >
          <svg class="nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
            <rect x="3" y="4" width="18" height="6" rx="1" />
            <rect x="3" y="14" width="18" height="6" rx="1" />
            <path d="M7 7h.01M7 17h.01" />
          </svg>
          <span class="nav-label">Workers</span>
          <span class="nav-badges">
            <span
              v-if="(fleet.overview.workers_version_mismatch ?? 0) > 0"
              class="nav-badge badge-amber"
              title="Workers with a version mismatch"
            >
              {{ fleet.overview.workers_version_mismatch }}
            </span>
            <span class="nav-badge" title="Known workers">{{ fleet.overview.workers_known ?? 0 }}</span>
          </span>
        </RouterLink>

        <RouterLink
          to="/inventory"
          class="nav-item"
          active-class="nav-item-active"
          @click="closeMobileMenu"
        >
          <svg class="nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
            <path d="M21 8a2 2 0 0 0-1-1.73l-7-4a2 2 0 0 0-2 0l-7 4A2 2 0 0 0 3 8v8a2 2 0 0 0 1 1.73l7 4a2 2 0 0 0 2 0l7-4A2 2 0 0 0 21 16Z" />
            <path d="m3.3 7 8.7 5 8.7-5M12 22V12" />
          </svg>
          <span class="nav-label">Inventory</span>
        </RouterLink>

        <RouterLink
          to="/usage"
          class="nav-item"
          active-class="nav-item-active"
          @click="closeMobileMenu"
        >
          <svg class="nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
            <path d="M3 3v18h18" />
            <rect x="7" y="12" width="3" height="6" rx="0.5" />
            <rect x="12" y="8" width="3" height="10" rx="0.5" />
            <rect x="17" y="5" width="3" height="13" rx="0.5" />
          </svg>
          <span class="nav-label">Usage</span>
        </RouterLink>

        <RouterLink
          to="/tasks"
          class="nav-item"
          active-class="nav-item-active"
          @click="closeMobileMenu"
        >
          <svg class="nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
            <path d="M9 6h11M9 12h11M9 18h11" />
            <path d="M4 6l1 1 2-2M4 12l1 1 2-2M4 18l1 1 2-2" />
          </svg>
          <span class="nav-label">Tasks</span>
        </RouterLink>

        <RouterLink
          v-if="session.canOperate"
          to="/bulk"
          class="nav-item"
          active-class="nav-item-active"
          @click="closeMobileMenu"
        >
          <svg class="nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
            <polyline points="4 17 10 11 4 5" />
            <line x1="12" y1="19" x2="20" y2="19" />
          </svg>
          <span class="nav-label">Bulk exec</span>
        </RouterLink>

        <RouterLink
          to="/runbooks"
          class="nav-item"
          active-class="nav-item-active"
          @click="closeMobileMenu"
        >
          <svg class="nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
            <path d="M4 19.5A2.5 2.5 0 0 1 6.5 17H20" />
            <path d="M6.5 2H20v20H6.5A2.5 2.5 0 0 1 4 19.5v-15A2.5 2.5 0 0 1 6.5 2z" />
            <path d="M9 7h7M9 11h5" />
          </svg>
          <span class="nav-label">Runbooks</span>
        </RouterLink>

        <RouterLink
          to="/tokens"
          class="nav-item"
          active-class="nav-item-active"
          @click="closeMobileMenu"
        >
          <svg class="nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
            <path d="M21 2l-2 2m-7.61 7.61a5.5 5.5 0 1 1-7.778 7.778 5.5 5.5 0 0 1 7.777-7.777zm0 0L15.5 7.5m0 0l3 3L22 7l-3-3m-3.5 3.5L19 4" />
          </svg>
          <span class="nav-label">Tokens</span>
          <span class="nav-badge">{{ totalTokens }}</span>
        </RouterLink>

        <RouterLink
          to="/audit"
          class="nav-item"
          active-class="nav-item-active"
          @click="closeMobileMenu"
        >
          <svg class="nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
            <path d="M14 3H6a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V9z" />
            <path d="M14 3v6h6M8 13h8M8 17h8" />
          </svg>
          <span class="nav-label">Audit</span>
        </RouterLink>

        <RouterLink
          v-if="session.isAdmin"
          to="/recordings"
          class="nav-item"
          active-class="nav-item-active"
          @click="closeMobileMenu"
        >
          <svg class="nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
            <circle cx="12" cy="12" r="9" />
            <polygon points="10 8 16 12 10 16 10 8" />
          </svg>
          <span class="nav-label">Recordings</span>
        </RouterLink>

        <RouterLink
          v-if="session.isAdmin"
          to="/telegram"
          class="nav-item"
          active-class="nav-item-active"
          @click="closeMobileMenu"
        >
          <svg class="nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
            <path d="M22 2 11 13" />
            <path d="m22 2-7 20-4-9-9-4 20-7z" />
          </svg>
          <span class="nav-label">Telegram</span>
        </RouterLink>

        <RouterLink
          to="/security"
          class="nav-item"
          active-class="nav-item-active"
          @click="closeMobileMenu"
        >
          <svg class="nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
            <path d="M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z" />
            <path d="m9 12 2 2 4-4" />
          </svg>
          <span class="nav-label">Security (2FA)</span>
          <span v-if="session.totpEnrolled" class="nav-badge badge-emerald" title="2FA enabled">ON</span>
        </RouterLink>

        <RouterLink
          v-if="session.canOperate"
          to="/main"
          class="nav-item"
          active-class="nav-item-active"
          @click="closeMobileMenu"
        >
          <svg class="nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
            <circle cx="12" cy="12" r="9" />
            <circle cx="12" cy="12" r="3" />
            <path d="M12 3v6M12 15v6M3 12h6M15 12h6" />
          </svg>
          <span class="nav-label">Main Agent</span>
        </RouterLink>

        <RouterLink
          v-if="session.canOperate"
          to="/projects"
          class="nav-item"
          active-class="nav-item-active"
          @click="closeMobileMenu"
        >
          <svg class="nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
            <path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z" />
          </svg>
          <span class="nav-label">Projects</span>
        </RouterLink>

        <RouterLink
          to="/agent"
          class="nav-item"
          active-class="nav-item-active"
          @click="closeMobileMenu"
        >
          <svg class="nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
            <path d="M12 3a7 7 0 0 0-7 7v4l-2 3h18l-2-3v-4a7 7 0 0 0-7-7z" />
            <circle cx="9.5" cy="10.5" r="1" />
            <circle cx="14.5" cy="10.5" r="1" />
          </svg>
          <span class="nav-label">Server Agent</span>
          <span class="nav-badges">
            <span
              v-if="pendingApprovalCount > 0"
              class="nav-badge badge-amber"
              title="Pending approvals"
            >
              {{ pendingApprovalCount }}
            </span>
            <span v-if="agent.busy" class="pulse-dot" title="Agent is busy"></span>
          </span>
        </RouterLink>
      </nav>

      <div class="sidebar-footer">
        <div class="stream-status-list">
          <div class="stream-status-row">
            <span class="stream-dot" :class="fleet.sseConnected ? 'dot-live' : 'dot-off'"></span>
            <span>Fleet stream</span>
          </div>
          <div class="stream-status-row">
            <span class="stream-dot" :class="agent.sseConnected ? 'dot-live' : 'dot-off'"></span>
            <span>Agent stream</span>
          </div>
        </div>
        <button type="button" class="btn btn-ghost btn-full" @click="handleLogout">
          Sign out
        </button>
      </div>
    </aside>

    <div v-if="mobileMenuOpen" class="mobile-backdrop" @click="closeMobileMenu"></div>

    <div class="app-main">
      <header class="app-topbar">
        <button
          type="button"
          class="btn btn-ghost btn-sm mobile-menu-trigger"
          aria-label="Open navigation"
          @click="mobileMenuOpen = true"
        >
          Menu
        </button>
        <span class="app-topbar-title">{{ route.meta.title ?? 'mini-harness' }}</span>
        <span v-if="session.level" class="badge-subtle role-badge mobile-only-badge">{{ session.level }}</span>
        <span v-if="verifiedLabel" class="badge-subtle verified-badge mobile-only-badge">verified {{ verifiedLabel }}</span>
        <span v-if="agent.busy" class="pulse-dot mobile-only-badge" title="Agent running"></span>

        <div ref="alertsTrayRef" class="topbar-actions">
          <button
            type="button"
            class="btn btn-xs"
            :class="notifications.enabled ? 'btn-emerald' : 'btn-ghost'"
            :disabled="!notifications.isSupported"
            :title="
              notifications.permission === 'denied'
                ? 'Browser notifications blocked in site settings'
                : 'Toggle browser desktop notifications for fleet alerts'
            "
            @click="handleToggleBrowserNotifications"
          >
            {{ notifButtonLabel }}
          </button>

          <button
            type="button"
            class="btn btn-ghost btn-xs alerts-bell-btn"
            aria-label="Fleet alerts and notification preferences"
            :aria-expanded="alertsTrayOpen"
            @click.stop="toggleAlertsTray"
          >
            <svg class="bell-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
              <path d="M18 8A6 6 0 0 0 6 8c0 7-3 9-3 9h18s-3-2-3-9" />
              <path d="M13.73 21a2 2 0 0 1-3.46 0" />
            </svg>
            <span class="alerts-bell-label">Alerts</span>
            <span
              v-if="notifications.unreadCount > 0"
              class="nav-badge badge-amber"
            >
              {{ notifications.unreadCount }}
            </span>
          </button>

          <div
            v-if="alertsTrayOpen"
            class="alerts-tray"
            role="dialog"
            aria-label="Fleet alerts tray"
            @click.stop
          >
            <div class="alerts-tray-head">
              <strong>Fleet Alerts</strong>
              <div class="rmm-action-row">
                <button
                  v-if="notifications.recentAlerts.length > 0"
                  type="button"
                  class="btn btn-ghost btn-xs"
                  @click="notifications.clearRecent()"
                >
                  Clear
                </button>
                <button
                  type="button"
                  class="btn btn-ghost btn-xs"
                  aria-label="Close alerts tray"
                  @click="alertsTrayOpen = false"
                >
                  &times;
                </button>
              </div>
            </div>

            <div class="alerts-prefs-box">
              <div class="alerts-prefs-row">
                <span class="text-xs">
                  Desktop notifications
                  <span class="mono text-muted">({{ notifications.permission }})</span>
                </span>
                <button
                  type="button"
                  class="btn btn-xs"
                  :class="notifications.enabled ? 'btn-emerald' : 'btn-secondary'"
                  :disabled="!notifications.isSupported"
                  @click="handleToggleBrowserNotifications"
                >
                  {{ notifications.enabled ? 'Disable' : 'Enable' }}
                </button>
              </div>

              <label class="files-checkbox-label text-xs">
                <input
                  type="checkbox"
                  :checked="notifications.onlyWhenHidden"
                  @change="notifications.setOnlyWhenHidden(($event.target as HTMLInputElement).checked)"
                />
                <span>Only notify when tab is hidden</span>
              </label>

              <div class="alerts-mute-section">
                <div class="text-xs text-muted">Mute events:</div>
                <div class="alerts-mute-grid">
                  <label
                    v-for="ev in ALERT_EVENT_KINDS"
                    :key="ev.kind"
                    class="files-checkbox-label text-xs"
                  >
                    <input
                      type="checkbox"
                      :checked="notifications.isMuted(ev.kind)"
                      @change="notifications.toggleMute(ev.kind)"
                    />
                    <span class="mono">{{ ev.kind }}</span>
                  </label>
                </div>
              </div>
            </div>

            <div class="alerts-list">
              <div v-if="notifications.recentAlerts.length === 0" class="alerts-empty text-xs text-muted">
                No recent alerts in this session.
              </div>
              <div
                v-for="alert in notifications.recentAlerts"
                :key="alert.uid"
                class="alert-tray-item"
              >
                <div class="alert-tray-item-head">
                  <span class="cell-primary text-xs">{{ alert.title }}</span>
                  <span class="text-xs text-muted" :title="formatTimestamp(alert.ts_ms)">
                    {{ formatRelativeTime(alert.ts_ms) }}
                  </span>
                </div>
                <div class="text-xs text-secondary">{{ alert.body }}</div>
                <div class="alert-tray-tags">
                  <span class="nav-badge mono">{{ alert.kind }}</span>
                  <span v-if="alert.worker_id" class="nav-badge badge-indigo mono">
                    {{ alert.worker_id }}
                  </span>
                </div>
              </div>
            </div>
          </div>
        </div>
      </header>

      <main class="main-content">
        <slot />
      </main>
    </div>
  </div>
</template>
