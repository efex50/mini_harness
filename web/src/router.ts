import { createRouter, createWebHashHistory } from 'vue-router';
import DashboardView from '@/views/DashboardView.vue';
import ConnectionsView from '@/views/ConnectionsView.vue';
import WorkersView from '@/views/WorkersView.vue';
import TasksView from '@/views/TasksView.vue';
import BulkExecView from '@/views/BulkExecView.vue';
import RunbooksView from '@/views/RunbooksView.vue';
import TokensView from '@/views/TokensView.vue';
import AuditView from '@/views/AuditView.vue';
import AgentView from '@/views/AgentView.vue';
import RecordingsView from '@/views/RecordingsView.vue';
import InventoryView from '@/views/InventoryView.vue';
import UsageView from '@/views/UsageView.vue';
import TelegramView from '@/views/TelegramView.vue';
import SecurityView from '@/views/SecurityView.vue';
import MainAgentView from '@/views/MainAgentView.vue';
import ProjectsView from '@/views/ProjectsView.vue';
import AccountsView from '@/views/AccountsView.vue';
import PairingView from '@/views/PairingView.vue';
import MainConfigView from '@/views/MainConfigView.vue';
import SchedulesView from '@/views/SchedulesView.vue';
import SkillsView from '@/views/SkillsView.vue';
import SettingsView from '@/views/SettingsView.vue';

// `meta.group` mirrors the group ids in `@/lib/navTree`.
export const router = createRouter({
  history: createWebHashHistory(),
  routes: [
    {
      path: '/',
      name: 'dashboard',
      component: DashboardView,
      meta: { title: 'Dashboard', group: 'overview' },
    },
    {
      path: '/connections',
      name: 'connections',
      component: ConnectionsView,
      meta: { title: 'Connections', group: 'fleet' },
    },
    {
      path: '/workers',
      name: 'workers',
      component: WorkersView,
      meta: { title: 'Workers', group: 'fleet' },
    },
    {
      path: '/inventory',
      name: 'inventory',
      component: InventoryView,
      meta: { title: 'Inventory', group: 'fleet' },
    },
    {
      path: '/pairings',
      name: 'pairings',
      component: PairingView,
      meta: { title: 'Pairing', group: 'fleet' },
    },
    {
      path: '/usage',
      name: 'usage',
      component: UsageView,
      meta: { title: 'Usage', group: 'accounts' },
    },
    {
      path: '/accounts',
      name: 'accounts',
      component: AccountsView,
      meta: { title: 'Accounts & Quotas', group: 'accounts' },
    },
    {
      path: '/tasks',
      name: 'tasks',
      component: TasksView,
      meta: { title: 'Tasks', group: 'fleet' },
    },
    {
      path: '/bulk',
      name: 'bulk',
      component: BulkExecView,
      meta: { title: 'Bulk exec', group: 'fleet' },
    },
    {
      path: '/runbooks',
      name: 'runbooks',
      component: RunbooksView,
      meta: { title: 'Runbooks', group: 'fleet' },
    },
    {
      path: '/tokens',
      name: 'tokens',
      component: TokensView,
      meta: { title: 'Tokens', group: 'security' },
    },
    {
      path: '/audit',
      name: 'audit',
      component: AuditView,
      meta: { title: 'Audit', group: 'security' },
    },
    {
      path: '/skills',
      name: 'skills',
      component: SkillsView,
      meta: { title: 'Skills', group: 'security' },
    },
    {
      path: '/recordings',
      name: 'recordings',
      component: RecordingsView,
      meta: { title: 'Recordings', group: 'fleet' },
    },
    {
      path: '/telegram',
      name: 'telegram',
      component: TelegramView,
      meta: { title: 'Telegram', group: 'settings' },
    },
    {
      path: '/settings',
      name: 'settings',
      component: SettingsView,
      meta: { title: 'Server Settings', group: 'settings' },
    },
    {
      path: '/security',
      name: 'security',
      component: SecurityView,
      meta: { title: 'Security (2FA)', group: 'security' },
    },
    {
      path: '/agent',
      name: 'agent',
      component: AgentView,
      meta: { title: 'Server Agent', group: 'main-agent' },
    },
    {
      path: '/main',
      name: 'main',
      component: MainAgentView,
      meta: { title: 'Main Agent', group: 'main-agent' },
    },
    {
      path: '/main/schedules',
      name: 'main-schedules',
      component: SchedulesView,
      meta: { title: 'Schedules', group: 'main-agent' },
    },
    {
      path: '/main/config',
      name: 'main-config',
      component: MainConfigView,
      meta: { title: 'Modes', group: 'projects' },
    },
    {
      path: '/projects',
      name: 'projects',
      component: ProjectsView,
      meta: { title: 'Projects', group: 'projects' },
    },
    {
      path: '/:pathMatch(.*)*',
      redirect: '/',
    },
  ],
});
