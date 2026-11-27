<script setup lang="ts">
import { onMounted, onUnmounted, watch } from 'vue';
import { RouterView } from 'vue-router';
import AppShell from '@/components/AppShell.vue';
import ToastStack from '@/components/ToastStack.vue';
import { useAgentStore } from '@/stores/agent';
import { useBulkExecStore } from '@/stores/bulkExec';
import { useFleetStore } from '@/stores/fleet';
import { useSessionStore } from '@/stores/session';
import LoginView from '@/views/LoginView.vue';

const session = useSessionStore();
const fleet = useFleetStore();
const agent = useAgentStore();
const bulkExec = useBulkExecStore();

function startLiveSync(): void {
  void fleet.refreshAll();
  fleet.connectSse();
  void agent.loadConfig();
  agent.connectStream();
}

function stopLiveSync(): void {
  fleet.reset();
  agent.clearLocal();
  bulkExec.reset();
}

watch(
  () => session.authenticated,
  (isAuth) => {
    if (isAuth) {
      startLiveSync();
    } else {
      stopLiveSync();
    }
  }
);

onMounted(async () => {
  const ok = await session.checkSession();
  if (ok) {
    startLiveSync();
  }
});

onUnmounted(() => {
  fleet.disconnectSse();
  agent.disconnectStream();
});
</script>

<template>
  <ToastStack />

  <div v-if="session.checking" class="boot-screen">
    <div class="boot-spinner" aria-hidden="true"></div>
    <span class="text-sm text-muted">Checking session...</span>
  </div>

  <LoginView v-else-if="!session.authenticated" />

  <AppShell v-else>
    <RouterView />
  </AppShell>
</template>
