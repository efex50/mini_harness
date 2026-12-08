<script setup lang="ts">
import { onMounted, ref } from 'vue';
import StatusPill from '@/components/StatusPill.vue';
import {
  apiTotpConfirm,
  apiTotpDisable,
  apiTotpEnroll,
  apiTotpStatus,
} from '@/api/http';
import { copyToClipboard } from '@/lib/clipboard';
import { formatTimestamp } from '@/lib/format';
import { useSessionStore } from '@/stores/session';
import { useToastsStore } from '@/stores/toasts';
import type { TotpEnrollResponse, TotpStatusResponse } from '@/types/api';

const session = useSessionStore();
const toasts = useToastsStore();

const loading = ref(false);
const error = ref('');
const status = ref<TotpStatusResponse>({
  enrolled: false,
  created_at: null,
  recovery_remaining: 0,
});

// Enroll flow state
const enrolling = ref(false);
const confirming = ref(false);
const challenge = ref<TotpEnrollResponse | null>(null);
const confirmCode = ref('');
const confirmError = ref('');
const recoveryCodes = ref<string[]>([]);

// Disable flow state
const disabling = ref(false);
const disableUseRecovery = ref(false);
const disableCode = ref('');
const disableError = ref('');

async function loadStatus(): Promise<void> {
  if (loading.value) return;
  loading.value = true;
  error.value = '';
  try {
    status.value = await apiTotpStatus();
  } catch (err) {
    const msg = err instanceof Error ? err.message : 'Failed to load 2FA status';
    error.value = msg;
    toasts.pushToast('2FA status load failed', msg, 'error');
  } finally {
    loading.value = false;
  }
}

async function startEnroll(): Promise<void> {
  if (enrolling.value) return;
  enrolling.value = true;
  confirmError.value = '';
  error.value = '';
  try {
    challenge.value = await apiTotpEnroll();
    confirmCode.value = '';
    recoveryCodes.value = [];
  } catch (err) {
    const msg = err instanceof Error ? err.message : 'Failed to start 2FA enrollment';
    error.value = msg;
    toasts.pushToast('2FA enrollment failed', msg, 'error');
  } finally {
    enrolling.value = false;
  }
}

function cancelEnroll(): void {
  challenge.value = null;
  confirmCode.value = '';
  confirmError.value = '';
}

async function submitConfirm(): Promise<void> {
  if (confirming.value || !confirmCode.value.trim()) return;
  confirming.value = true;
  confirmError.value = '';
  try {
    const res = await apiTotpConfirm(confirmCode.value.trim());
    recoveryCodes.value = res.recovery_codes ?? [];
    challenge.value = null;
    confirmCode.value = '';
    await Promise.all([session.refreshSession(), loadStatus()]);
    toasts.pushToast('2FA enabled', 'Save your single-use recovery codes now.', 'success');
  } catch (err) {
    const msg = err instanceof Error ? err.message : 'Failed to confirm TOTP code';
    confirmError.value = msg;
  } finally {
    confirming.value = false;
  }
}

async function submitDisable(): Promise<void> {
  if (disabling.value || !disableCode.value.trim()) return;
  disabling.value = true;
  disableError.value = '';
  try {
    await apiTotpDisable(
      disableUseRecovery.value
        ? { recovery_code: disableCode.value.trim() }
        : { code: disableCode.value.trim() }
    );
    disableCode.value = '';
    recoveryCodes.value = [];
    await Promise.all([session.refreshSession(), loadStatus()]);
    toasts.pushToast('2FA disabled', 'TOTP two-factor authentication has been removed.', 'info');
  } catch (err) {
    const msg = err instanceof Error ? err.message : 'Failed to disable 2FA';
    disableError.value = msg;
  } finally {
    disabling.value = false;
  }
}

async function handleCopy(label: string, text: string): Promise<void> {
  const ok = await copyToClipboard(text);
  if (ok) {
    toasts.pushToast('Copied', `${label} copied to clipboard.`, 'success', 3000);
  } else {
    toasts.pushToast('Copy failed', 'Unable to write to clipboard.', 'error');
  }
}

function copyAllRecoveryCodes(): Promise<void> {
  return handleCopy('All recovery codes', recoveryCodes.value.join('\n'));
}

onMounted(() => {
  void loadStatus();
});
</script>

<template>
  <div class="page-container">
    <header class="page-header">
      <div>
        <h1 class="page-title">Security (2FA)</h1>
        <p class="page-subtitle">
          Protect sensitive step-up operations with RFC 6238 TOTP authenticator codes and single-use recovery codes.
        </p>
      </div>
      <div class="page-actions">
        <button
          type="button"
          class="btn btn-secondary btn-sm"
          :disabled="loading"
          @click="loadStatus"
        >
          {{ loading ? 'Loading...' : 'Refresh' }}
        </button>
      </div>
    </header>

    <div v-if="error" class="alert-error" role="alert">
      {{ error }}
    </div>

    <!-- Current Status Card -->
    <section class="card">
      <div class="card-head">
        <div class="tg-status-badges">
          <h2 class="card-title">TOTP Two-Factor Authentication</h2>
          <StatusPill
            :status="status.enrolled ? 'active' : 'offline'"
            :label="status.enrolled ? 'Enrolled' : 'Not enrolled'"
          />
        </div>
        <span class="nav-badge mono">
          {{ session.isSso ? 'SSO session' : 'Token session' }}
          <template v-if="session.tokenName"> · {{ session.tokenName }}</template>
        </span>
      </div>

      <div class="kpi-grid">
        <div class="kpi-card">
          <span class="kpi-label">Status</span>
          <span class="kpi-value" :class="status.enrolled ? 'text-emerald' : 'text-muted'">
            {{ status.enrolled ? 'Enabled' : 'Disabled' }}
          </span>
          <span class="kpi-meta">
            {{ status.enrolled ? 'Required on step-up verification' : 'Optional second factor' }}
          </span>
        </div>
        <div class="kpi-card">
          <span class="kpi-label">Enrolled At</span>
          <span class="kpi-value text-sm mono">
            {{ status.created_at ? formatTimestamp(status.created_at) : '—' }}
          </span>
          <span class="kpi-meta">RFC 6238 · SHA-1 · 6 digits · 30s</span>
        </div>
        <div class="kpi-card">
          <span class="kpi-label">Recovery Codes Remaining</span>
          <span
            class="kpi-value"
            :class="
              !status.enrolled
                ? 'text-muted'
                : status.recovery_remaining <= 2
                  ? 'text-amber'
                  : 'text-emerald'
            "
          >
            {{ status.enrolled ? status.recovery_remaining : '—' }}
          </span>
          <span class="kpi-meta">Single-use backup codes</span>
        </div>
      </div>
    </section>

    <!-- One-time Recovery Codes Reveal Banner -->
    <section v-if="recoveryCodes.length > 0" class="card sec-recovery-card" role="region" aria-label="Recovery codes">
      <div class="card-head">
        <div>
          <h2 class="card-title text-amber">Save your single-use recovery codes</h2>
          <p class="text-xs text-muted">
            Store these {{ recoveryCodes.length }} recovery codes in a password manager or offline vault. They will <strong>not</strong> be shown again once you leave or refresh this page.
          </p>
        </div>
        <div class="rmm-action-row">
          <button type="button" class="btn btn-amber btn-sm" @click="copyAllRecoveryCodes">
            Copy All
          </button>
          <button type="button" class="btn btn-ghost btn-sm" @click="recoveryCodes = []">
            I saved them
          </button>
        </div>
      </div>

      <div class="sec-recovery-grid">
        <code v-for="rc in recoveryCodes" :key="rc" class="sec-recovery-code mono">
          {{ rc }}
        </code>
      </div>
    </section>

    <!-- Enrollment Flow -->
    <section v-if="!status.enrolled" class="card">
      <div class="card-head">
        <h2 class="card-title">Enable 2FA</h2>
      </div>

      <div v-if="!challenge" class="sec-enroll-intro">
        <p class="text-sm text-secondary">
          Add an authenticator app (such as 1Password, Bitwarden, Authy, or Google Authenticator) to require a 6-digit TOTP code for sensitive actions.
        </p>
        <div>
          <button
            type="button"
            class="btn btn-primary btn-sm"
            :disabled="enrolling"
            @click="startEnroll"
          >
            {{ enrolling ? 'Starting setup...' : 'Enable 2FA' }}
          </button>
        </div>
      </div>

      <div v-else class="sec-enroll-setup">
        <p class="text-sm text-secondary">
          1. Copy the Base32 secret or <code class="mono">otpauth://</code> URI into your authenticator app (no external QR services are contacted).
        </p>

        <div class="field-group">
          <label class="field-label">Manual Entry Secret (Base32)</label>
          <div class="sec-copy-row">
            <code class="sec-code-box mono">{{ challenge.secret_b32 }}</code>
            <button
              type="button"
              class="btn btn-secondary btn-sm"
              @click="handleCopy('Base32 secret', challenge.secret_b32)"
            >
              Copy Secret
            </button>
          </div>
        </div>

        <div class="field-group">
          <label class="field-label">Authenticator URI (otpauth://)</label>
          <div class="sec-copy-row">
            <code class="sec-code-box mono sec-uri-box">{{ challenge.otpauth_uri }}</code>
            <button
              type="button"
              class="btn btn-secondary btn-sm"
              @click="handleCopy('otpauth URI', challenge.otpauth_uri)"
            >
              Copy URI
            </button>
          </div>
        </div>

        <form class="sec-confirm-form" @submit.prevent="submitConfirm">
          <p class="text-sm text-secondary">
            2. Enter the 6-digit code generated by your authenticator app to confirm and activate 2FA.
          </p>

          <div class="sec-inline-form">
            <input
              v-model="confirmCode"
              type="text"
              inputmode="numeric"
              autocomplete="one-time-code"
              maxlength="12"
              class="input mono"
              placeholder="123456"
              :disabled="confirming"
              required
            />
            <button
              type="submit"
              class="btn btn-primary btn-sm"
              :disabled="confirming || !confirmCode.trim()"
            >
              {{ confirming ? 'Confirming...' : 'Confirm & Enable' }}
            </button>
            <button
              type="button"
              class="btn btn-ghost btn-sm"
              :disabled="confirming"
              @click="cancelEnroll"
            >
              Cancel
            </button>
          </div>

          <div v-if="confirmError" class="alert-error" role="alert">
            {{ confirmError }}
          </div>
        </form>
      </div>
    </section>

    <!-- Disable Flow -->
    <section v-else class="card">
      <div class="card-head">
        <h2 class="card-title">Disable 2FA</h2>
      </div>
      <p class="text-sm text-muted">
        To remove TOTP two-factor authentication from your account, verify with a current 6-digit authenticator code or one of your unused recovery codes.
      </p>

      <form class="sec-disable-form" @submit.prevent="submitDisable">
        <div class="stepup-totp-head">
          <label class="field-label" for="sec-disable-code-input">
            {{ disableUseRecovery ? 'Single-use recovery code' : '6-digit authenticator code' }}
          </label>
          <button
            type="button"
            class="btn-link-inline text-xs"
            :disabled="disabling"
            @click="disableUseRecovery = !disableUseRecovery; disableCode = ''"
          >
            {{ disableUseRecovery ? 'Use authenticator code' : 'Use recovery code instead' }}
          </button>
        </div>

        <div class="sec-inline-form">
          <input
            id="sec-disable-code-input"
            v-model="disableCode"
            type="text"
            :inputmode="disableUseRecovery ? 'text' : 'numeric'"
            :autocomplete="disableUseRecovery ? 'off' : 'one-time-code'"
            :maxlength="disableUseRecovery ? 32 : 12"
            class="input mono"
            :placeholder="disableUseRecovery ? 'XXXX-XXXX-XXXX' : '123456'"
            :disabled="disabling"
            required
          />
          <button
            type="submit"
            class="btn btn-rose btn-sm"
            :disabled="disabling || !disableCode.trim()"
          >
            {{ disabling ? 'Disabling...' : 'Disable 2FA' }}
          </button>
        </div>

        <div v-if="disableError" class="alert-error" role="alert">
          {{ disableError }}
        </div>
      </form>
    </section>
  </div>
</template>
