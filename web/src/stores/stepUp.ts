import { defineStore } from 'pinia';
import { ref } from 'vue';
import { ApiError, apiReauth, registerStepUpHandler } from '@/api/http';
import { useSessionStore } from '@/stores/session';
import type { ReauthRequest } from '@/types/api';

export const useStepUpStore = defineStore('stepUp', () => {
  const visible = ref(false);
  const reason = ref('');
  const submitting = ref(false);
  const error = ref('');
  const totpRequired = ref(false);

  let resolveWaiter: (() => void) | null = null;
  let rejectWaiter: ((err: Error) => void) | null = null;

  function openPrompt(promptReason: string): Promise<void> {
    const session = useSessionStore();
    reason.value = promptReason;
    error.value = '';
    submitting.value = false;
    totpRequired.value = session.totpEnrolled;
    visible.value = true;
    return new Promise<void>((resolve, reject) => {
      resolveWaiter = resolve;
      rejectWaiter = reject;
    });
  }

  registerStepUpHandler(openPrompt);

  function clearWaiters(): void {
    resolveWaiter = null;
    rejectWaiter = null;
  }

  async function submit(payload: ReauthRequest): Promise<boolean> {
    if (submitting.value) return false;
    submitting.value = true;
    error.value = '';
    try {
      const session = useSessionStore();
      const effectivePayload: ReauthRequest = {
        ...payload,
        remember_session:
          session.totpEnrolled || totpRequired.value ? false : Boolean(payload.remember_session),
      };
      const res = await apiReauth(effectivePayload);
      if (res.ok) {
        session.setStepUpRemainingSecs(res.step_up_remaining_secs);
        visible.value = false;
        reason.value = '';
        totpRequired.value = false;
        const resolve = resolveWaiter;
        clearWaiters();
        resolve?.();
        return true;
      }
      error.value = 'Verification failed.';
      return false;
    } catch (err) {
      if (err instanceof ApiError) {
        const bodyObj =
          err.body && typeof err.body === 'object' ? (err.body as Record<string, unknown>) : null;
        if (err.status === 401 && bodyObj?.totp_required === true) {
          totpRequired.value = true;
          error.value = 'Enter your 6-digit authenticator code or a recovery code to continue.';
        } else if (err.status === 401 && err.message.startsWith('Request failed')) {
          error.value = 'Invalid credentials.';
        } else if (err.status === 429) {
          error.value = err.message;
        } else {
          error.value = err.message;
        }
      } else {
        error.value = 'Unable to verify credentials. Check server connectivity.';
      }
      return false;
    } finally {
      submitting.value = false;
    }
  }

  function cancel(): void {
    visible.value = false;
    reason.value = '';
    error.value = '';
    totpRequired.value = false;
    submitting.value = false;
    const reject = rejectWaiter;
    clearWaiters();
    reject?.(new Error('Step-up verification cancelled'));
  }

  return {
    visible,
    reason,
    submitting,
    error,
    totpRequired,
    submit,
    cancel,
  };
});
