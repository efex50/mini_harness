import { defineStore } from 'pinia';
import { computed, ref } from 'vue';
import { ApiError, apiGet, apiPost, registerUnauthorizedHandler, setCsrfToken } from '@/api/http';
import type { AdminLevel, LoginResponse, SessionResponse, ShellRecordingPolicy } from '@/types/api';

const LEVEL_RANK: Record<AdminLevel, number> = { viewer: 0, operator: 1, admin: 2 };

export const useSessionStore = defineStore('session', () => {
  const authenticated = ref(false);
  const csrf = ref('');
  const checking = ref(true);
  const loggingIn = ref(false);
  const loginError = ref('');
  const level = ref<AdminLevel | null>(null);
  const tokenName = ref('');
  const ssoEnabled = ref(false);
  const stepUpExpiresAtMs = ref(0);
  const shellRecording = ref<ShellRecordingPolicy>('optional');

  /** Whether the signed-in credential is at least `min`. */
  function atLeast(min: AdminLevel): boolean {
    return level.value !== null && LEVEL_RANK[level.value] >= LEVEL_RANK[min];
  }
  const canOperate = computed(() => atLeast('operator'));
  const isAdmin = computed(() => atLeast('admin'));

  function setStepUpRemainingSecs(secs: number | null | undefined): void {
    if (typeof secs === 'number' && secs > 0) {
      stepUpExpiresAtMs.value = Date.now() + secs * 1000;
    } else {
      stepUpExpiresAtMs.value = 0;
    }
  }

  function stepUpRemainingSecs(nowMs = Date.now()): number {
    if (stepUpExpiresAtMs.value <= nowMs) return 0;
    return Math.ceil((stepUpExpiresAtMs.value - nowMs) / 1000);
  }

  function markUnauthenticated(): void {
    authenticated.value = false;
    csrf.value = '';
    level.value = null;
    tokenName.value = '';
    stepUpExpiresAtMs.value = 0;
    setCsrfToken('');
  }

  registerUnauthorizedHandler(() => {
    markUnauthenticated();
  });

  async function checkSession(): Promise<boolean> {
    checking.value = true;
    try {
      const res = await apiGet<SessionResponse>('/api/session');
      authenticated.value = Boolean(res.authenticated);
      level.value = res.level ?? null;
      tokenName.value = res.token_name ?? '';
      ssoEnabled.value = Boolean(res.sso_enabled);
      csrf.value = res.csrf ?? '';
      if (res.shell_recording) {
        shellRecording.value = res.shell_recording;
      }
      setStepUpRemainingSecs(res.step_up_remaining_secs);
      setCsrfToken(csrf.value);
      return authenticated.value;
    } catch {
      markUnauthenticated();
      return false;
    } finally {
      checking.value = false;
    }
  }

  async function login(token: string): Promise<boolean> {
    loginError.value = '';
    loggingIn.value = true;
    try {
      const res = await apiPost<LoginResponse>('/api/login', { token: token.trim() });
      authenticated.value = Boolean(res.ok);
      level.value = res.level ?? null;
      csrf.value = res.csrf ?? '';
      if (res.shell_recording) {
        shellRecording.value = res.shell_recording;
      }
      setStepUpRemainingSecs(res.step_up_remaining_secs);
      setCsrfToken(csrf.value);
      return authenticated.value;
    } catch (err) {
      if (err instanceof ApiError) {
        loginError.value = err.message;
      } else {
        loginError.value = 'Unable to sign in. Check server connectivity.';
      }
      markUnauthenticated();
      return false;
    } finally {
      loggingIn.value = false;
    }
  }

  async function logout(): Promise<void> {
    try {
      await apiPost('/api/logout', {});
    } catch {
      // Clear local session regardless of server response.
    } finally {
      markUnauthenticated();
    }
  }

  return {
    authenticated,
    csrf,
    checking,
    loggingIn,
    loginError,
    level,
    tokenName,
    ssoEnabled,
    stepUpExpiresAtMs,
    shellRecording,
    setStepUpRemainingSecs,
    stepUpRemainingSecs,
    atLeast,
    canOperate,
    isAdmin,
    checkSession,
    login,
    logout,
    markUnauthenticated,
  };
});
