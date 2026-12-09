<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue';
import { RouterLink, useRoute, useRouter } from 'vue-router';
import CommandPalette from '@/components/CommandPalette.vue';
import { formatRelativeTime, formatTimestamp } from '@/lib/format';
import { groupIdForRoute, visibleNavTree, type NavBadge, type NavGroup } from '@/lib/navTree';
import { useAccountsStore } from '@/stores/accounts';
import { useAgentStore } from '@/stores/agent';
import { useBulkExecStore } from '@/stores/bulkExec';
import { useFleetStore } from '@/stores/fleet';
import { ALERT_EVENT_KINDS, useNotificationsStore } from '@/stores/notifications';
import { useSessionStore } from '@/stores/session';
import { useToastsStore } from '@/stores/toasts';

const NAV_GROUPS_KEY = 'mh.navGroups';
/** Remaining-quota percentage below which the quotaWarn badge lights up. */
const QUOTA_WARN_PCT = 20;

const route = useRoute();
const router = useRouter();
const session = useSessionStore();
const fleet = useFleetStore();
const agent = useAgentStore();
const accounts = useAccountsStore();
const bulkExec = useBulkExecStore();
const notifications = useNotificationsStore();
const toasts = useToastsStore();

const mobileMenuOpen = ref(false);
const alertsTrayOpen = ref(false);
const alertsTrayRef = ref<HTMLElement | null>(null);
const nowMs = ref(Date.now());
let verifiedTimer: number | null = null;
let pollingActive = false;

// ---- Collapsible nav tree -------------------------------------------------

function loadGroupState(): Record<string, boolean> {
  try {
    const raw = window.localStorage.getItem(NAV_GROUPS_KEY);
    if (!raw) return {};
    const parsed: unknown = JSON.parse(raw);
    if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) {
      const out: Record<string, boolean> = {};
      for (const [k, v] of Object.entries(parsed as Record<string, unknown>)) {
        if (typeof v === 'boolean') out[k] = v;
      }
      return out;
    }
  } catch {
    // Corrupt or unavailable storage: fall back to defaults.
  }
  return {};
}

function saveGroupState(): void {
  try {
    window.localStorage.setItem(NAV_GROUPS_KEY, JSON.stringify(groupState.value));
  } catch {
    // Storage may be unavailable (private mode); state stays in memory.
  }
}

/** Missing key means "open" (default). */
const groupState = ref<Record<string, boolean>>(loadGroupState());

const groups = computed<NavGroup[]>(() => visibleNavTree((min) => session.atLeast(min)));

function isGroupOpen(id: string): boolean {
  return groupState.value[id] !== false;
}

function toggleGroup(id: string): void {
  groupState.value = { ...groupState.value, [id]: !isGroupOpen(id) };
  saveGroupState();
}

function openActiveGroup(): void {
  const id =
    (typeof route.meta.group === 'string' ? route.meta.group : undefined) ?? groupIdForRoute(route.path);
  if (id && !isGroupOpen(id)) {
    groupState.value = { ...groupState.value, [id]: true };
    saveGroupState();
  }
}

watch(() => route.fullPath, openActiveGroup, { immediate: true });

// ---- Badges ---------------------------------------------------------------

const totalTokens = computed(
  () => fleet.overview.tokens_active + fleet.overview.tokens_frozen
);

const pendingApprovalCount = computed(() => agent.pendingApprovals.length);

// `pendingPairingsCount` is provided by the fleet store (Wave B4).
const pendingPairingsCount = computed(
  () => (fleet as unknown as { pendingPairingsCount?: number }).pendingPairingsCount ?? 0
);

const quotaWarn = computed(() => {
  if (!session.isAdmin) return false;
  const worst = accounts.worstRemaining as number | null | undefined;
  return typeof worst === 'number' && worst < QUOTA_WARN_PCT;
});

function badgeCount(kind: NavBadge): number {
  switch (kind) {
    case 'pairings':
      return pendingPairingsCount.value;
    case 'approvals':
      return pendingApprovalCount.value;
    case 'quotaWarn':
      return quotaWarn.value ? 1 : 0;
  }
}

function badgeTitle(kind: NavBadge): string {
  switch (kind) {
    case 'pairings':
      return 'Pending pairing requests';
    case 'approvals':
      return 'Pending approvals';
    case 'quotaWarn':
      return `An account is below ${QUOTA_WARN_PCT}% remaining quota`;
  }
}

function groupBadgeTotal(group: NavGroup): number {
  return group.items.reduce((sum, i) => sum + (i.badge ? badgeCount(i.badge) : 0), 0);
}

// ---- Quota polling --------------------------------------------------------

function syncQuotaPolling(): void {
  const want = session.isAdmin;
  if (want && !pollingActive) {
    pollingActive = true;
    accounts.startPolling();
  } else if (!want && pollingActive) {
    pollingActive = false;
    accounts.stopPolling();
  }
}

watch(() => session.isAdmin, syncQuotaPolling);

function openAccounts(): void {
  closeMobileMenu();
  void router.push('/accounts');
}

// ---- Alerts tray & misc ---------------------------------------------------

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
  syncQuotaPolling();
});

onBeforeUnmount(() => {
  if (verifiedTimer !== null) window.clearInterval(verifiedTimer);
  window.removeEventListener('click', handleDocumentClick);
  window.removeEventListener('keydown', handleDocumentKeydown);
  if (pollingActive) {
    pollingActive = false;
    accounts.stopPolling();
  }
});

const verifiedLabel = computed(() => {
  const secs = session.stepUpRemainingSecs(nowMs.value);
  if (secs <= 0) return '';
  return `${Math.max(1, Math.ceil(secs / 60))}m`;
});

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
  if (pollingActive) {
    pollingActive = false;
    accounts.stopPolling();
  }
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
        <div v-for="group in groups" :key="group.id" class="nav-group" :data-group="group.id">
          <button
            type="button"
            class="nav-item nav-group-head"
            :aria-expanded="isGroupOpen(group.id)"
            @click="toggleGroup(group.id)"
          >
            <svg class="nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" v-html="group.icon"></svg>
            <span class="nav-label">{{ group.label }}</span>
            <span
              v-if="!isGroupOpen(group.id) && groupBadgeTotal(group) > 0"
              class="nav-badge badge-amber"
            >{{ groupBadgeTotal(group) }}</span>
            <svg
              class="nav-chevron"
              :class="{ 'nav-chevron-open': isGroupOpen(group.id) }"
              viewBox="0 0 24 24"
              fill="none"
              stroke="currentColor"
              stroke-width="2"
              aria-hidden="true"
            >
              <path d="m9 6 6 6-6 6" />
            </svg>
          </button>

          <div v-show="isGroupOpen(group.id)" class="nav-group-items">
            <RouterLink
              v-for="item in group.items"
              :key="item.route"
              :to="item.route"
              class="nav-item nav-item-nested"
              active-class=""
              exact-active-class="nav-item-active"
              @click="closeMobileMenu"
            >
              <svg class="nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" v-html="item.icon"></svg>
              <span class="nav-label">{{ item.label }}</span>
              <span class="nav-badges">
                <template v-if="item.route === '/connections'">
                  <span class="nav-badge badge-emerald" title="Workers">{{ fleet.overview.workers }}W</span>
                  <span class="nav-badge badge-indigo" title="Clients">{{ fleet.overview.clients }}C</span>
                </template>
                <template v-else-if="item.route === '/workers'">
                  <span
                    v-if="(fleet.overview.workers_version_mismatch ?? 0) > 0"
                    class="nav-badge badge-amber"
                    title="Workers with a version mismatch"
                  >{{ fleet.overview.workers_version_mismatch }}</span>
                  <span class="nav-badge" title="Known workers">{{ fleet.overview.workers_known ?? 0 }}</span>
                </template>
                <span v-else-if="item.route === '/tokens'" class="nav-badge">{{ totalTokens }}</span>
                <span
                  v-else-if="item.route === '/security' && session.totpEnrolled"
                  class="nav-badge badge-emerald"
                  title="2FA enabled"
                >ON</span>
                <span v-if="item.route === '/agent' && agent.busy" class="pulse-dot" title="Agent is busy"></span>
                <span
                  v-if="item.badge && badgeCount(item.badge) > 0"
                  class="nav-badge badge-amber"
                  :title="badgeTitle(item.badge)"
                >{{ badgeCount(item.badge) }}</span>
              </span>
            </RouterLink>
          </div>
        </div>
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
            v-if="session.isAdmin && accounts.compactSummary"
            type="button"
            class="btn btn-ghost btn-xs quota-chip"
            :class="{ 'quota-chip-warn': quotaWarn }"
            :title="quotaWarn ? `An account is below ${QUOTA_WARN_PCT}% remaining quota` : 'Live account quotas — open Accounts & Quotas'"
            data-testid="quota-chip"
            @click="openAccounts"
          >
            <span class="mono">{{ accounts.compactSummary }}</span>
            <span v-if="quotaWarn" class="nav-badge badge-amber">!</span>
          </button>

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

<style scoped>
.nav-group {
  display: flex;
  flex-direction: column;
  gap: 2px;
  margin-bottom: 4px;
}

.nav-group-head {
  width: 100%;
  background: transparent;
  border: 0;
  cursor: pointer;
  text-align: left;
  font-size: 0.78rem;
  text-transform: uppercase;
  letter-spacing: 0.04em;
}

.nav-chevron {
  width: 14px;
  height: 14px;
  flex-shrink: 0;
  transition: transform 0.15s ease;
}

.nav-chevron-open {
  transform: rotate(90deg);
}

.nav-group-items {
  display: flex;
  flex-direction: column;
  gap: 2px;
}

.nav-item-nested {
  padding-left: 22px;
}

.quota-chip {
  display: inline-flex;
  align-items: center;
  gap: 6px;
}

.quota-chip-warn {
  border-color: var(--amber, #f59e0b);
}
</style>
