<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref } from 'vue';
import { RouterLink, useRoute } from 'vue-router';
import CommandPalette from '@/components/CommandPalette.vue';
import { useAgentStore } from '@/stores/agent';
import { useBulkExecStore } from '@/stores/bulkExec';
import { useFleetStore } from '@/stores/fleet';
import { useSessionStore } from '@/stores/session';

const route = useRoute();
const session = useSessionStore();
const fleet = useFleetStore();
const agent = useAgentStore();
const bulkExec = useBulkExecStore();

const mobileMenuOpen = ref(false);
const nowMs = ref(Date.now());
let verifiedTimer: number | null = null;

onMounted(() => {
  verifiedTimer = window.setInterval(() => {
    nowMs.value = Date.now();
  }, 15_000);
});

onBeforeUnmount(() => {
  if (verifiedTimer !== null) window.clearInterval(verifiedTimer);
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

function closeMobileMenu(): void {
  mobileMenuOpen.value = false;
}

async function handleLogout(): Promise<void> {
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
      <header class="mobile-topbar">
        <button
          type="button"
          class="btn btn-ghost btn-sm"
          aria-label="Open navigation"
          @click="mobileMenuOpen = true"
        >
          Menu
        </button>
        <span class="mobile-page-title">{{ route.meta.title ?? 'mini-harness' }}</span>
        <span v-if="session.level" class="badge-subtle role-badge">{{ session.level }}</span>
        <span v-if="verifiedLabel" class="badge-subtle verified-badge">verified {{ verifiedLabel }}</span>
        <span v-if="agent.busy" class="pulse-dot" title="Agent running"></span>
      </header>

      <main class="main-content">
        <slot />
      </main>
    </div>
  </div>
</template>
