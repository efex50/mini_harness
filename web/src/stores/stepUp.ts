import { defineStore } from 'pinia';
import { ref } from 'vue';
import { ApiError, apiReauth, registerStepUpHandler } from '@/api/http';
import { useSessionStore } from '@/stores/session';

export const useStepUpStore = defineStore('stepUp', () => {
  const visible = ref(false);
  const reason = ref('');
  const submitting = ref(false);
  const error = ref('');

  let resolveWaiter: (() => void) | null = null;
  let rejectWaiter: ((err: Error) => void) | null = null;

  function openPrompt(promptReason: string): Promise<void> {
    reason.value = promptReason;
    error.value = '';
    submitting.value = false;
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

  async function submit(token: string): Promise<boolean> {
    const trimmed = token.trim();
    if (!trimmed || submitting.value) return false;
    submitting.value = true;
    error.value = '';
    try {
      const res = await apiReauth(trimmed);
      if (res.ok) {
        const session = useSessionStore();
        session.setStepUpRemainingSecs(res.step_up_remaining_secs);
        visible.value = false;
        reason.value = '';
        const resolve = resolveWaiter;
        clearWaiters();
        resolve?.();
        return true;
      }
      error.value = 'Verification failed.';
      return false;
    } catch (err) {
      if (err instanceof ApiError) {
        if (err.status === 401 && err.message.startsWith('Request failed')) {
          error.value = 'Invalid admin token.';
        } else if (err.status === 429 && err.message.startsWith('Request failed')) {
          error.value = 'Too many attempts. Please wait and try again.';
        } else {
          error.value = err.message;
        }
      } else {
        error.value = 'Unable to verify token. Check server connectivity.';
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
    submit,
    cancel,
  };
});
