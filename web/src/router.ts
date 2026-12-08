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

export const router = createRouter({
  history: createWebHashHistory(),
  routes: [
    {
      path: '/',
      name: 'dashboard',
      component: DashboardView,
      meta: { title: 'Dashboard' },
    },
    {
      path: '/connections',
      name: 'connections',
      component: ConnectionsView,
      meta: { title: 'Connections' },
    },
    {
      path: '/workers',
      name: 'workers',
      component: WorkersView,
      meta: { title: 'Workers' },
    },
    {
      path: '/inventory',
      name: 'inventory',
      component: InventoryView,
      meta: { title: 'Inventory' },
    },
    {
      path: '/usage',
      name: 'usage',
      component: UsageView,
      meta: { title: 'Usage' },
    },
    {
      path: '/tasks',
      name: 'tasks',
      component: TasksView,
      meta: { title: 'Tasks' },
    },
    {
      path: '/bulk',
      name: 'bulk',
      component: BulkExecView,
      meta: { title: 'Bulk exec' },
    },
    {
      path: '/runbooks',
      name: 'runbooks',
      component: RunbooksView,
      meta: { title: 'Runbooks' },
    },
    {
      path: '/tokens',
      name: 'tokens',
      component: TokensView,
      meta: { title: 'Tokens' },
    },
    {
      path: '/audit',
      name: 'audit',
      component: AuditView,
      meta: { title: 'Audit' },
    },
    {
      path: '/recordings',
      name: 'recordings',
      component: RecordingsView,
      meta: { title: 'Recordings' },
    },
    {
      path: '/telegram',
      name: 'telegram',
      component: TelegramView,
      meta: { title: 'Telegram' },
    },
    {
      path: '/security',
      name: 'security',
      component: SecurityView,
      meta: { title: 'Security (2FA)' },
    },
    {
      path: '/agent',
      name: 'agent',
      component: AgentView,
      meta: { title: 'Server Agent' },
    },
    {
      path: '/main',
      name: 'main',
      component: MainAgentView,
      meta: { title: 'Main Agent' },
    },
    {
      path: '/projects',
      name: 'projects',
      component: ProjectsView,
      meta: { title: 'Projects' },
    },
    {
      path: '/:pathMatch(.*)*',
      redirect: '/',
    },
  ],
});
