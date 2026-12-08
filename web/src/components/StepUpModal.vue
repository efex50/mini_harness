<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, ref, watch } from 'vue';
import { useSessionStore } from '@/stores/session';
import { useStepUpStore } from '@/stores/stepUp';
import type { ReauthRequest } from '@/types/api';

const session = useSessionStore();
const stepUp = useStepUpStore();

const token = ref('');
const totpCode = ref('');
const recoveryCode = ref('');
const useRecoveryCode = ref(false);
const rememberSession = ref(false);

const tokenInputRef = ref<HTMLInputElement | null>(null);
const totpInputRef = ref<HTMLInputElement | null>(null);
const recoveryInputRef = ref<HTMLInputElement | null>(null);

const showTokenInput = computed(() => !session.isSso);
const showTotpSection = computed(() => session.totpEnrolled || stepUp.totpRequired);
const allowRememberSession = computed(() => !showTotpSection.value && !session.totpEnrolled);

const subtitle = computed(() => {
  if (session.isSso && showTotpSection.value) {
    return 'Verify with your authenticator app or a recovery code to continue.';
  }
  if (showTotpSection.value) {
    return 'Re-enter your admin token and 2FA code to continue.';
  }
  if (session.isSso) {
    return 'SSO step-up verification requires TOTP 2FA.';
  }
  return 'Re-enter your admin token to continue.';
});

const canSubmit = computed(() => {
  if (stepUp.submitting) return false;
  if (showTokenInput.value && !token.value.trim()) return false;
  if (showTotpSection.value) {
    return useRecoveryCode.value ? recoveryCode.value.trim().length > 0 : totpCode.value.trim().length > 0;
  }
  return showTokenInput.value;
});

function clearSensitive(): void {
  token.value = '';
  totpCode.value = '';
  recoveryCode.value = '';
  useRecoveryCode.value = false;
  rememberSession.value = false;
}

watch(
  () => stepUp.visible,
  async (isVisible) => {
    clearSensitive();
    if (isVisible) {
      await nextTick();
      if (showTokenInput.value) {
        tokenInputRef.value?.focus();
      } else if (showTotpSection.value) {
        totpInputRef.value?.focus();
      }
    }
  }
);

watch(
  () => stepUp.totpRequired,
  async (required) => {
    if (required && stepUp.visible) {
      rememberSession.value = false;
      await nextTick();
      if (useRecoveryCode.value) {
        recoveryInputRef.value?.focus();
      } else {
        totpInputRef.value?.focus();
      }
    }
  }
);

watch(useRecoveryCode, async (isRecovery) => {
  totpCode.value = '';
  recoveryCode.value = '';
  if (!stepUp.visible) return;
  await nextTick();
  if (isRecovery) {
    recoveryInputRef.value?.focus();
  } else {
    totpInputRef.value?.focus();
  }
});

onBeforeUnmount(() => {
  clearSensitive();
});

async function handleSubmit(): Promise<void> {
  if (!canSubmit.value) return;
  const payload: ReauthRequest = {};
  if (showTokenInput.value) {
    payload.token = token.value.trim();
  }
  if (showTotpSection.value) {
    if (useRecoveryCode.value) {
      payload.recovery_code = recoveryCode.value.trim();
    } else {
      payload.totp_code = totpCode.value.trim();
    }
  }
  if (allowRememberSession.value && rememberSession.value) {
    payload.remember_session = true;
  }

  const ok = await stepUp.submit(payload);
  if (ok) {
    clearSensitive();
  } else {
    // Clear one-time codes on failure, keep token if server just prompted for TOTP.
    totpCode.value = '';
    recoveryCode.value = '';
    if (!stepUp.totpRequired) {
      token.value = '';
    }
  }
}

function handleCancel(): void {
  clearSensitive();
  stepUp.cancel();
}
</script>

<template>
  <div
    v-if="stepUp.visible"
    class="modal-backdrop"
    role="dialog"
    aria-modal="true"
    aria-labelledby="step-up-modal-title"
    @click.self="handleCancel"
    @keydown.esc="handleCancel"
  >
    <div class="modal-card">
      <div class="modal-head">
        <div>
          <h2 id="step-up-modal-title" class="modal-title">Confirm it's you</h2>
          <p class="modal-subtitle">
            {{ subtitle }}
          </p>
        </div>
        <button
          type="button"
          class="btn btn-ghost btn-xs"
          aria-label="Cancel verification"
          :disabled="stepUp.submitting"
          @click="handleCancel"
        >
          &times;
        </button>
      </div>

      <form class="modal-body" @submit.prevent="handleSubmit">
        <p v-if="stepUp.reason" class="text-xs text-muted modal-reason">
          {{ stepUp.reason }}
        </p>

        <div v-if="showTokenInput" class="field-group">
          <label class="field-label" for="step-up-token-input">Admin token</label>
          <input
            id="step-up-token-input"
            ref="tokenInputRef"
            v-model="token"
            type="password"
            class="input"
            placeholder="Paste admin secret token..."
            autocomplete="current-password"
            :disabled="stepUp.submitting"
            required
          />
        </div>

        <div v-if="showTotpSection" class="field-group">
          <div class="stepup-totp-head">
            <label
              class="field-label"
              :for="useRecoveryCode ? 'step-up-recovery-input' : 'step-up-totp-input'"
            >
              {{ useRecoveryCode ? 'Single-use recovery code' : '6-digit authenticator code' }}
            </label>
            <button
              type="button"
              class="btn-link-inline text-xs"
              :disabled="stepUp.submitting"
              @click="useRecoveryCode = !useRecoveryCode"
            >
              {{ useRecoveryCode ? 'Use authenticator code' : 'Use recovery code instead' }}
            </button>
          </div>

          <input
            v-if="!useRecoveryCode"
            id="step-up-totp-input"
            ref="totpInputRef"
            v-model="totpCode"
            type="text"
            inputmode="numeric"
            autocomplete="one-time-code"
            maxlength="12"
            class="input mono"
            placeholder="123456"
            :disabled="stepUp.submitting"
            required
          />

          <input
            v-else
            id="step-up-recovery-input"
            ref="recoveryInputRef"
            v-model="recoveryCode"
            type="text"
            autocomplete="off"
            maxlength="32"
            class="input mono"
            placeholder="XXXX-XXXX-XXXX"
            :disabled="stepUp.submitting"
            required
          />
        </div>

        <div v-if="session.isSso && !showTotpSection" class="alert-error" role="alert">
          Your SSO session does not have TOTP 2FA enrolled. Enroll TOTP under Security (2FA) or sign in again via SSO to refresh step-up.
        </div>

        <label v-if="allowRememberSession" class="files-checkbox-label text-xs">
          <input
            v-model="rememberSession"
            type="checkbox"
            :disabled="stepUp.submitting"
          />
          <span>Remember verification for the rest of this browser session</span>
        </label>

        <div v-if="stepUp.error" class="alert-error" role="alert">
          {{ stepUp.error }}
        </div>

        <div class="modal-footer">
          <button
            type="button"
            class="btn btn-ghost btn-sm"
            :disabled="stepUp.submitting"
            @click="handleCancel"
          >
            Cancel
          </button>
          <button
            type="submit"
            class="btn btn-primary btn-sm"
            :disabled="!canSubmit"
          >
            {{ stepUp.submitting ? 'Verifying...' : 'Verify' }}
          </button>
        </div>
      </form>
    </div>
  </div>
</template>
