import { defineStore } from 'pinia';
import { ref } from 'vue';
import type { SecretPayload } from '@/types/api';

export type ToastVariant = 'info' | 'success' | 'warning' | 'error' | 'secret';

export interface ToastItem {
  uid: string;
  variant: ToastVariant;
  title: string;
  message?: string;
  secret?: SecretPayload;
  sticky: boolean;
}

let seq = 0;

export const useToastsStore = defineStore('toasts', () => {
  const items = ref<ToastItem[]>([]);

  function dismiss(uid: string): void {
    items.value = items.value.filter((item) => item.uid !== uid);
  }

  function pushToast(
    title: string,
    message = '',
    variant: Exclude<ToastVariant, 'secret'> = 'info',
    timeoutMs = 5000
  ): string {
    const uid = `toast-${++seq}`;
    items.value.push({
      uid,
      variant,
      title,
      message,
      sticky: false,
    });
    if (timeoutMs > 0 && typeof window !== 'undefined') {
      window.setTimeout(() => dismiss(uid), timeoutMs);
    }
    return uid;
  }

  function pushSecret(payload: SecretPayload): string {
    const existing = items.value.find(
      (item) =>
        item.variant === 'secret' &&
        item.secret?.id === payload.id &&
        item.secret?.secret === payload.secret
    );
    if (existing) return existing.uid;

    const uid = `secret-${++seq}`;
    items.value.unshift({
      uid,
      variant: 'secret',
      title: `Token Secret Created: ${payload.name}`,
      message: `Role: ${payload.role} · ID: ${payload.id}. Copy now — this secret is shown only once.`,
      secret: payload,
      sticky: true,
    });
    return uid;
  }

  function clearAll(): void {
    items.value = [];
  }

  return {
    items,
    dismiss,
    pushToast,
    pushSecret,
    clearAll,
  };
});
