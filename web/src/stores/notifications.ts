import { defineStore } from 'pinia';
import { computed, ref } from 'vue';
import type { FleetAlertEvent, KnownAlertEvent } from '@/types/api';
import { useToastsStore } from './toasts';

export const ALERT_EVENT_KINDS: ReadonlyArray<{ kind: KnownAlertEvent; label: string }> = [
  { kind: 'worker.offline', label: 'Worker offline' },
  { kind: 'task.failed', label: 'Task failed' },
  { kind: 'disk.high', label: 'High disk usage' },
  { kind: 'token.expiring', label: 'Token expiring' },
  { kind: 'task.interrupted', label: 'Task interrupted' },
  { kind: 'approval.requested', label: 'Approval requested' },
  { kind: 'enrollment.pending', label: 'Enrollment pending' },
];

export interface RecentAlertItem extends FleetAlertEvent {
  uid: string;
  read: boolean;
}

interface StoredPrefs {
  enabled: boolean;
  onlyWhenHidden: boolean;
  mutedEvents: Record<string, boolean>;
}

const STORAGE_KEY = 'mh_browser_notifications_v1';
const MAX_RECENT_ALERTS = 50;

let alertSeq = 0;

function readBrowserPermission(): NotificationPermission | 'unsupported' {
  if (typeof window === 'undefined' || !('Notification' in window)) {
    return 'unsupported';
  }
  return window.Notification.permission;
}

function loadPrefs(): StoredPrefs {
  const defaults: StoredPrefs = {
    enabled: false,
    onlyWhenHidden: true,
    mutedEvents: {},
  };
  if (typeof window === 'undefined') return defaults;
  try {
    const raw = window.localStorage.getItem(STORAGE_KEY);
    if (!raw) return defaults;
    const parsed = JSON.parse(raw) as Partial<StoredPrefs>;
    return {
      enabled: Boolean(parsed.enabled),
      onlyWhenHidden: parsed.onlyWhenHidden !== undefined ? Boolean(parsed.onlyWhenHidden) : true,
      mutedEvents:
        parsed.mutedEvents && typeof parsed.mutedEvents === 'object' ? { ...parsed.mutedEvents } : {},
    };
  } catch {
    return defaults;
  }
}

function savePrefs(prefs: StoredPrefs): void {
  if (typeof window === 'undefined') return;
  try {
    window.localStorage.setItem(STORAGE_KEY, JSON.stringify(prefs));
  } catch {
    // Ignore storage quota or private-mode errors.
  }
}

export const useNotificationsStore = defineStore('notifications', () => {
  const initial = loadPrefs();
  const permission = ref<NotificationPermission | 'unsupported'>(readBrowserPermission());
  const enabled = ref<boolean>(initial.enabled && permission.value === 'granted');
  const onlyWhenHidden = ref<boolean>(initial.onlyWhenHidden);
  const mutedEvents = ref<Record<string, boolean>>(initial.mutedEvents);
  const recentAlerts = ref<RecentAlertItem[]>([]);

  const unreadCount = computed(() => recentAlerts.value.filter((a) => !a.read).length);
  const isSupported = computed(() => permission.value !== 'unsupported');

  function persist(): void {
    savePrefs({
      enabled: enabled.value,
      onlyWhenHidden: onlyWhenHidden.value,
      mutedEvents: mutedEvents.value,
    });
  }

  function syncPermission(): void {
    permission.value = readBrowserPermission();
    if (permission.value !== 'granted' && enabled.value) {
      enabled.value = false;
      persist();
    }
  }

  /**
   * Explicitly requests browser notification permission ONLY from a user click handler.
   */
  async function requestEnable(): Promise<boolean> {
    if (typeof window === 'undefined' || !('Notification' in window)) {
      permission.value = 'unsupported';
      enabled.value = false;
      persist();
      return false;
    }

    if (window.Notification.permission === 'granted') {
      permission.value = 'granted';
      enabled.value = true;
      persist();
      return true;
    }

    if (window.Notification.permission === 'denied') {
      permission.value = 'denied';
      enabled.value = false;
      persist();
      return false;
    }

    try {
      const result = await window.Notification.requestPermission();
      permission.value = result;
      enabled.value = result === 'granted';
      persist();
      return enabled.value;
    } catch {
      permission.value = readBrowserPermission();
      enabled.value = permission.value === 'granted';
      persist();
      return enabled.value;
    }
  }

  async function toggleEnabled(): Promise<boolean> {
    if (enabled.value) {
      enabled.value = false;
      persist();
      return false;
    }
    return requestEnable();
  }

  function setOnlyWhenHidden(val: boolean): void {
    onlyWhenHidden.value = val;
    persist();
  }

  function isMuted(kind: string): boolean {
    return Boolean(mutedEvents.value[kind]);
  }

  function toggleMute(kind: string): void {
    mutedEvents.value = {
      ...mutedEvents.value,
      [kind]: !mutedEvents.value[kind],
    };
    persist();
  }

  function markAllRead(): void {
    recentAlerts.value = recentAlerts.value.map((a) => (a.read ? a : { ...a, read: true }));
  }

  function clearRecent(): void {
    recentAlerts.value = [];
  }

  function handleAlert(alert: FleetAlertEvent): void {
    if (!alert || typeof alert.title !== 'string') return;
    const item: RecentAlertItem = {
      ...alert,
      uid: `alert-${++alertSeq}-${alert.ts_ms ?? Date.now()}`,
      read: false,
    };
    recentAlerts.value = [item, ...recentAlerts.value].slice(0, MAX_RECENT_ALERTS);

    const muted = isMuted(alert.kind);
    if (muted) return;

    const isHidden =
      typeof document !== 'undefined' && document.visibilityState === 'hidden';

    // Show in-app toast when the tab is visible.
    if (!isHidden) {
      const toasts = useToastsStore();
      const variant =
        alert.kind === 'task.failed' || alert.kind === 'worker.offline' || alert.kind === 'disk.high'
          ? 'error'
          : 'warning';
      toasts.pushToast(alert.title, alert.body, variant, 6500);
    }

    // Fire native browser Notification strictly when enabled, granted, unmuted, and visibility matches.
    syncPermission();
    if (
      enabled.value &&
      permission.value === 'granted' &&
      (!onlyWhenHidden.value || isHidden) &&
      typeof window !== 'undefined' &&
      'Notification' in window
    ) {
      try {
        new window.Notification(alert.title, {
          body: alert.body,
          tag: alert.tag,
        });
      } catch {
        // Ignore browser notification constructor errors in restricted contexts.
      }
    }
  }

  return {
    permission,
    enabled,
    onlyWhenHidden,
    mutedEvents,
    recentAlerts,
    unreadCount,
    isSupported,
    syncPermission,
    requestEnable,
    toggleEnabled,
    setOnlyWhenHidden,
    isMuted,
    toggleMute,
    markAllRead,
    clearRecent,
    handleAlert,
  };
});
