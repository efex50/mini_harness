<script setup lang="ts">
import { ref } from 'vue';
import { useSessionStore } from '@/stores/session';

const session = useSessionStore();
const token = ref('');

async function handleSubmit(): Promise<void> {
  if (!token.value.trim() || session.loggingIn) return;
  const ok = await session.login(token.value);
  if (ok) {
    token.value = '';
  }
}
</script>

<template>
  <div class="login-page">
    <div class="login-card">
      <div class="login-brand">
        <div class="brand-logo brand-logo-lg" aria-hidden="true">MH</div>
        <div>
          <h1 class="login-title">mini-harness Admin</h1>
          <p class="login-subtitle">Authenticate with your server admin token to manage fleet &amp; agent.</p>
        </div>
      </div>

      <form class="login-form" @submit.prevent="handleSubmit">
        <label class="field-label" for="admin-token-input">Admin Token</label>
        <input
          id="admin-token-input"
          v-model="token"
          type="password"
          class="input"
          placeholder="Paste admin secret token..."
          autocomplete="current-password"
          autofocus
          required
        />

        <div v-if="session.loginError" class="alert-error" role="alert">
          {{ session.loginError }}
        </div>

        <button
          type="submit"
          class="btn btn-primary btn-full"
          :disabled="session.loggingIn || !token.trim()"
        >
          {{ session.loggingIn ? 'Signing in...' : 'Sign in' }}
        </button>
        <a v-if="session.ssoEnabled" class="btn btn-ghost btn-full" href="/auth/oidc/login">
          Sign in with SSO
        </a>
      </form>
    </div>
  </div>
</template>
