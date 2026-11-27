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
      path: '/agent',
      name: 'agent',
      component: AgentView,
      meta: { title: 'Server Agent' },
    },
    {
      path: '/:pathMatch(.*)*',
      redirect: '/',
    },
  ],
});
