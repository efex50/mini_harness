import type { AdminLevel } from '@/types/api';

/**
 * Single source of truth for navigation (sidebar tree + command palette).
 * `minLevel` is a UX-only filter; real authorization is enforced server-side.
 */
export type NavBadge = 'pairings' | 'approvals' | 'quotaWarn';

export interface NavItem {
  route: string;
  label: string;
  /** Inner SVG markup (static, trusted constants) rendered in a 24x24 viewBox. */
  icon: string;
  minLevel?: AdminLevel;
  badge?: NavBadge;
}

export interface NavGroup {
  id: string;
  label: string;
  icon: string;
  items: NavItem[];
}

const I = {
  grid:
    '<rect x="3" y="3" width="7" height="7" rx="1"/><rect x="14" y="3" width="7" height="7" rx="1"/><rect x="3" y="14" width="7" height="7" rx="1"/><rect x="14" y="14" width="7" height="7" rx="1"/>',
  connections:
    '<circle cx="6" cy="6" r="3"/><circle cx="18" cy="6" r="3"/><circle cx="12" cy="18" r="3"/><path d="M8.5 7.5 11 15.5M15.5 7.5 13 15.5"/>',
  workers:
    '<rect x="3" y="4" width="18" height="6" rx="1"/><rect x="3" y="14" width="18" height="6" rx="1"/><path d="M7 7h.01M7 17h.01"/>',
  inventory:
    '<path d="M21 8a2 2 0 0 0-1-1.73l-7-4a2 2 0 0 0-2 0l-7 4A2 2 0 0 0 3 8v8a2 2 0 0 0 1 1.73l7 4a2 2 0 0 0 2 0l7-4A2 2 0 0 0 21 16Z"/><path d="m3.3 7 8.7 5 8.7-5M12 22V12"/>',
  pairing:
    '<path d="M10 13a5 5 0 0 0 7.07 0l3-3a5 5 0 0 0-7.07-7.07l-1 1"/><path d="M14 11a5 5 0 0 0-7.07 0l-3 3a5 5 0 0 0 7.07 7.07l1-1"/>',
  tasks: '<path d="M9 6h11M9 12h11M9 18h11"/><path d="M4 6l1 1 2-2M4 12l1 1 2-2M4 18l1 1 2-2"/>',
  bulk: '<polyline points="4 17 10 11 4 5"/><line x1="12" y1="19" x2="20" y2="19"/>',
  runbooks:
    '<path d="M4 19.5A2.5 2.5 0 0 1 6.5 17H20"/><path d="M6.5 2H20v20H6.5A2.5 2.5 0 0 1 4 19.5v-15A2.5 2.5 0 0 1 6.5 2z"/><path d="M9 7h7M9 11h5"/>',
  recordings: '<circle cx="12" cy="12" r="9"/><polygon points="10 8 16 12 10 16 10 8"/>',
  main: '<circle cx="12" cy="12" r="9"/><circle cx="12" cy="12" r="3"/><path d="M12 3v6M12 15v6M3 12h6M15 12h6"/>',
  agent:
    '<path d="M12 3a7 7 0 0 0-7 7v4l-2 3h18l-2-3v-4a7 7 0 0 0-7-7z"/><circle cx="9.5" cy="10.5" r="1"/><circle cx="14.5" cy="10.5" r="1"/>',
  clock: '<circle cx="12" cy="12" r="9"/><path d="M12 7v5l3 2"/>',
  folder: '<path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"/>',
  sliders:
    '<path d="M4 21v-7M4 10V3M12 21v-9M12 8V3M20 21v-5M20 12V3M1 14h6M9 8h6M17 16h6"/>',
  accounts:
    '<circle cx="9" cy="8" r="4"/><path d="M2 21v-1a6 6 0 0 1 6-6h2a6 6 0 0 1 6 6v1"/><path d="M17 11a3 3 0 0 0 0-6M22 21v-1a5 5 0 0 0-3-4.6"/>',
  usage:
    '<path d="M3 3v18h18"/><rect x="7" y="12" width="3" height="6" rx="0.5"/><rect x="12" y="8" width="3" height="10" rx="0.5"/><rect x="17" y="5" width="3" height="13" rx="0.5"/>',
  tokens:
    '<path d="M21 2l-2 2m-7.61 7.61a5.5 5.5 0 1 1-7.778 7.778 5.5 5.5 0 0 1 7.777-7.777zm0 0L15.5 7.5m0 0l3 3L22 7l-3-3m-3.5 3.5L19 4"/>',
  shield: '<path d="M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z"/><path d="m9 12 2 2 4-4"/>',
  audit: '<path d="M14 3H6a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V9z"/><path d="M14 3v6h6M8 13h8M8 17h8"/>',
  skills: '<path d="m12 2 3 7 7 .6-5.3 4.7 1.6 7-6.3-3.8L5.7 21.3l1.6-7L2 9.6 9 9z"/>',
  settings:
    '<circle cx="12" cy="12" r="3"/><path d="M19.4 15a1.7 1.7 0 0 0 .3 1.8l.1.1a2 2 0 1 1-2.8 2.8l-.1-.1a1.7 1.7 0 0 0-1.8-.3 1.7 1.7 0 0 0-1 1.5V21a2 2 0 1 1-4 0v-.1a1.7 1.7 0 0 0-1.1-1.5 1.7 1.7 0 0 0-1.8.3l-.1.1a2 2 0 1 1-2.8-2.8l.1-.1a1.7 1.7 0 0 0 .3-1.8 1.7 1.7 0 0 0-1.5-1H3a2 2 0 1 1 0-4h.1a1.7 1.7 0 0 0 1.5-1.1 1.7 1.7 0 0 0-.3-1.8l-.1-.1a2 2 0 1 1 2.8-2.8l.1.1a1.7 1.7 0 0 0 1.8.3H9a1.7 1.7 0 0 0 1-1.5V3a2 2 0 1 1 4 0v.1a1.7 1.7 0 0 0 1 1.5 1.7 1.7 0 0 0 1.8-.3l.1-.1a2 2 0 1 1 2.8 2.8l-.1.1a1.7 1.7 0 0 0-.3 1.8V9a1.7 1.7 0 0 0 1.5 1H21a2 2 0 1 1 0 4h-.1a1.7 1.7 0 0 0-1.5 1z"/>',
  telegram: '<path d="M22 2 11 13"/><path d="m22 2-7 20-4-9-9-4 20-7z"/>',
};

export const NAV_TREE: NavGroup[] = [
  {
    id: 'overview',
    label: 'Overview',
    icon: I.grid,
    items: [{ route: '/', label: 'Dashboard', icon: I.grid }],
  },
  {
    id: 'fleet',
    label: 'Fleet & Pairing',
    icon: I.connections,
    items: [
      { route: '/connections', label: 'Connections', icon: I.connections },
      { route: '/workers', label: 'Workers', icon: I.workers },
      { route: '/inventory', label: 'Inventory', icon: I.inventory },
      { route: '/pairings', label: 'Pairing', icon: I.pairing, minLevel: 'admin', badge: 'pairings' },
      { route: '/tasks', label: 'Tasks', icon: I.tasks },
      { route: '/bulk', label: 'Bulk exec', icon: I.bulk, minLevel: 'operator' },
      { route: '/runbooks', label: 'Runbooks', icon: I.runbooks },
      { route: '/recordings', label: 'Recordings', icon: I.recordings, minLevel: 'admin' },
    ],
  },
  {
    id: 'main-agent',
    label: 'Main Agent & Schedules',
    icon: I.main,
    items: [
      { route: '/main', label: 'Main Agent', icon: I.main, minLevel: 'operator' },
      { route: '/agent', label: 'Server Agent', icon: I.agent, badge: 'approvals' },
      { route: '/main/schedules', label: 'Schedules', icon: I.clock, minLevel: 'operator' },
    ],
  },
  {
    id: 'projects',
    label: 'Projects & Modes',
    icon: I.folder,
    items: [
      { route: '/projects', label: 'Projects', icon: I.folder, minLevel: 'operator' },
      { route: '/main/config', label: 'Modes', icon: I.sliders, minLevel: 'operator' },
    ],
  },
  {
    id: 'accounts',
    label: 'Accounts & Quotas',
    icon: I.accounts,
    items: [
      { route: '/accounts', label: 'Accounts & Quotas', icon: I.accounts, minLevel: 'admin', badge: 'quotaWarn' },
      { route: '/usage', label: 'Usage', icon: I.usage },
    ],
  },
  {
    id: 'security',
    label: 'Security & Skills',
    icon: I.shield,
    items: [
      { route: '/tokens', label: 'Tokens', icon: I.tokens },
      { route: '/security', label: 'Security (2FA)', icon: I.shield },
      { route: '/audit', label: 'Audit', icon: I.audit },
      { route: '/skills', label: 'Skills', icon: I.skills, minLevel: 'operator' },
    ],
  },
  {
    id: 'settings',
    label: 'Settings',
    icon: I.settings,
    items: [
      { route: '/settings', label: 'Server Settings', icon: I.settings, minLevel: 'admin' },
      { route: '/telegram', label: 'Telegram', icon: I.telegram, minLevel: 'admin' },
    ],
  },
];

/** Id of the group containing `path`, if any. */
export function groupIdForRoute(path: string): string | undefined {
  return NAV_TREE.find((g) => g.items.some((i) => i.route === path))?.id;
}

/** Groups with only the items the caller's level may see; empty groups dropped. */
export function visibleNavTree(atLeast: (min: AdminLevel) => boolean): NavGroup[] {
  return NAV_TREE.map((g) => ({
    ...g,
    items: g.items.filter((i) => !i.minLevel || atLeast(i.minLevel)),
  })).filter((g) => g.items.length > 0);
}
