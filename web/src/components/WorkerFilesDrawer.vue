<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue';
import {
  downloadWorkerFile,
  fetchWorkerFiles,
  formatWorkerApiError,
  uploadWorkerFileChunk,
} from '@/api/http';
import StatusPill from '@/components/StatusPill.vue';
import { formatBytes, formatTimestamp } from '@/lib/format';
import { useSessionStore } from '@/stores/session';
import { useToastsStore } from '@/stores/toasts';
import type { WorkerFileEntry, WorkerInventoryView } from '@/types/api';

const MAX_TRANSFER_BYTES = 32 * 1024 * 1024;
const UPLOAD_CHUNK_BYTES = 96 * 1024;

const props = defineProps<{
  workerId: string;
  worker: WorkerInventoryView | null;
}>();

const emit = defineEmits<{
  close: [];
}>();

const session = useSessionStore();
const toasts = useToastsStore();

const currentPath = ref('');
const entries = ref<WorkerFileEntry[]>([]);
const truncated = ref(false);
const loading = ref(false);
const listError = ref('');
const downloadingPath = ref<string | null>(null);

const fileInputEl = ref<HTMLInputElement | null>(null);
const selectedFile = ref<File | null>(null);
const targetName = ref('');
const overwrite = ref(false);
const uploading = ref(false);
const uploadCancelled = ref(false);
const uploadedBytes = ref(0);
const uploadTotalBytes = ref(0);
const uploadError = ref('');

let disposed = false;

const workerOnline = computed(() => props.worker?.online ?? true);
const canUpload = computed(() => session.isAdmin && props.worker?.upload === true);

const pathSegments = computed(() =>
  currentPath.value.split('/').filter((seg) => seg.length > 0)
);

const sortedEntries = computed(() =>
  [...entries.value].sort((a, b) => {
    const aDir = a.kind === 'dir' ? 0 : 1;
    const bDir = b.kind === 'dir' ? 0 : 1;
    if (aDir !== bDir) return aDir - bDir;
    return a.name.localeCompare(b.name);
  })
);

const uploadPct = computed(() => {
  if (uploadTotalBytes.value === 0) return uploading.value ? 100 : 0;
  return Math.min(100, Math.round((uploadedBytes.value / uploadTotalBytes.value) * 100));
});

const resolvedUploadPath = computed(() => {
  const cleanName = targetName.value.trim().replace(/^\/+/, '');
  if (!cleanName) return '';
  return joinPath(currentPath.value, cleanName);
});

function joinPath(base: string, name: string): string {
  const cleanBase = base.replace(/^\/+|\/+$/g, '');
  const cleanName = name.replace(/^\/+|\/+$/g, '');
  if (!cleanBase) return cleanName;
  if (!cleanName) return cleanBase;
  return `${cleanBase}/${cleanName}`;
}

function parentPath(path: string): string {
  const segs = path.split('/').filter((seg) => seg.length > 0);
  if (segs.length <= 1) return '';
  return segs.slice(0, -1).join('/');
}

function segmentPath(index: number): string {
  return pathSegments.value.slice(0, index + 1).join('/');
}

function randomUploadId(): string {
  const bytes = new Uint8Array(8);
  crypto.getRandomValues(bytes);
  return Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('');
}

function uint8ToBase64(bytes: Uint8Array): string {
  if (bytes.length === 0) return '';
  const BLOCK = 0x2000;
  const parts: string[] = [];
  for (let i = 0; i < bytes.length; i += BLOCK) {
    const slice = bytes.subarray(i, Math.min(i + BLOCK, bytes.length));
    parts.push(String.fromCharCode(...slice));
  }
  return btoa(parts.join(''));
}

async function sha256Hex(buf: ArrayBuffer): Promise<string> {
  if (!crypto?.subtle) {
    throw new Error('Web Crypto subtle.digest is unavailable in this browser context');
  }
  const digest = await crypto.subtle.digest('SHA-256', buf);
  return Array.from(new Uint8Array(digest), (b) => b.toString(16).padStart(2, '0')).join('');
}

async function loadDirectory(path = currentPath.value): Promise<void> {
  if (!session.canOperate || !workerOnline.value || disposed) return;
  loading.value = true;
  listError.value = '';
  try {
    const res = await fetchWorkerFiles(props.workerId, path);
    if (!disposed) {
      currentPath.value = res.path ?? path;
      entries.value = res.entries ?? [];
      truncated.value = Boolean(res.truncated);
    }
  } catch (err) {
    if (!disposed) {
      listError.value = formatWorkerApiError(err, 'Failed to list worker files');
    }
  } finally {
    loading.value = false;
  }
}

function enterDirectory(name: string): void {
  if (!workerOnline.value || loading.value) return;
  void loadDirectory(joinPath(currentPath.value, name));
}

function goUp(): void {
  if (!workerOnline.value || loading.value || currentPath.value === '') return;
  void loadDirectory(parentPath(currentPath.value));
}

function navigateTo(path: string): void {
  if (!workerOnline.value || loading.value) return;
  void loadDirectory(path);
}

async function handleDownload(entry: WorkerFileEntry): Promise<void> {
  if (!workerOnline.value || downloadingPath.value) return;
  const fullPath = joinPath(currentPath.value, entry.name);
  downloadingPath.value = fullPath;
  try {
    const res = await downloadWorkerFile(props.workerId, fullPath);
    if (disposed) return;

    const objectUrl = URL.createObjectURL(res.blob);
    const link = document.createElement('a');
    link.href = objectUrl;
    link.download = entry.name || res.filename;
    document.body.appendChild(link);
    link.click();
    link.remove();
    window.setTimeout(() => URL.revokeObjectURL(objectUrl), 1000);

    const hashPart = res.sha256 ? ` · sha256 ${res.sha256}` : '';
    toasts.pushToast(
      'File downloaded',
      `${entry.name} (${formatBytes(res.size)}${hashPart})`,
      'success',
      8000
    );
  } catch (err) {
    if (!disposed) {
      toasts.pushToast(
        'Download failed',
        formatWorkerApiError(err, 'Failed to download file'),
        'error'
      );
    }
  } finally {
    downloadingPath.value = null;
  }
}

function onFileSelected(event: Event): void {
  uploadError.value = '';
  const input = event.target as HTMLInputElement;
  const file = input.files?.[0] ?? null;
  selectedFile.value = file;
  if (file) {
    targetName.value = file.name;
    if (file.size > MAX_TRANSFER_BYTES) {
      uploadError.value = `File is ${formatBytes(file.size)}; maximum upload size is 32 MiB.`;
    }
  } else {
    targetName.value = '';
  }
}

function cancelUpload(): void {
  if (uploading.value) {
    uploadCancelled.value = true;
  }
}

async function startUpload(): Promise<void> {
  if (!canUpload.value || !workerOnline.value || uploading.value) return;
  const file = selectedFile.value;
  if (!file) return;

  if (file.size > MAX_TRANSFER_BYTES) {
    uploadError.value = `File is ${formatBytes(file.size)}; maximum upload size is 32 MiB.`;
    return;
  }

  const cleanTarget = targetName.value.trim().replace(/^\/+/, '');
  if (!cleanTarget) {
    uploadError.value = 'Target file name is required.';
    return;
  }
  if (cleanTarget.split('/').some((seg) => seg === '..')) {
    uploadError.value = 'Target name cannot contain ".." path segments.';
    return;
  }

  const destPath = joinPath(currentPath.value, cleanTarget);
  uploading.value = true;
  uploadCancelled.value = false;
  uploadedBytes.value = 0;
  uploadTotalBytes.value = file.size;
  uploadError.value = '';

  try {
    const wholeBuf = await file.arrayBuffer();
    if (disposed || uploadCancelled.value) {
      toasts.pushToast('Upload cancelled', cleanTarget, 'info');
      return;
    }
    const sha256 = await sha256Hex(wholeBuf);
    const uploadId = randomUploadId();

    if (file.size === 0) {
      await uploadWorkerFileChunk(props.workerId, {
        upload_id: uploadId,
        path: destPath,
        offset: 0,
        b64: '',
        final_chunk: true,
        sha256,
        total_size: 0,
        overwrite: overwrite.value,
      });
    } else {
      for (let offset = 0; offset < file.size; offset += UPLOAD_CHUNK_BYTES) {
        if (disposed || uploadCancelled.value) {
          toasts.pushToast('Upload cancelled', cleanTarget, 'info');
          return;
        }
        const end = Math.min(offset + UPLOAD_CHUNK_BYTES, file.size);
        const slice = new Uint8Array(wholeBuf, offset, end - offset);
        const finalChunk = end >= file.size;

        await uploadWorkerFileChunk(props.workerId, {
          upload_id: uploadId,
          path: destPath,
          offset,
          b64: uint8ToBase64(slice),
          final_chunk: finalChunk,
          total_size: file.size,
          overwrite: overwrite.value,
          ...(finalChunk ? { sha256 } : {}),
        });
        uploadedBytes.value = end;
      }
    }

    if (disposed) return;
    toasts.pushToast(
      'File uploaded',
      `${destPath} (${formatBytes(file.size)})`,
      'success'
    );
    selectedFile.value = null;
    targetName.value = '';
    if (fileInputEl.value) {
      fileInputEl.value.value = '';
    }
    await loadDirectory(currentPath.value);
  } catch (err) {
    if (!disposed) {
      const msg = formatWorkerApiError(err, 'Upload failed');
      uploadError.value = msg;
      toasts.pushToast('Upload failed', msg, 'error');
    }
  } finally {
    uploading.value = false;
    uploadCancelled.value = false;
  }
}

function handleKeydown(event: KeyboardEvent): void {
  if (event.key === 'Escape') {
    emit('close');
  }
}

function resetAndLoad(): void {
  currentPath.value = '';
  entries.value = [];
  truncated.value = false;
  listError.value = '';
  selectedFile.value = null;
  targetName.value = '';
  uploadError.value = '';
  uploadedBytes.value = 0;
  uploadTotalBytes.value = 0;
  if (uploading.value) {
    uploadCancelled.value = true;
  }
  if (session.canOperate && workerOnline.value) {
    void loadDirectory('');
  }
}

watch(
  () => props.workerId,
  () => {
    resetAndLoad();
  }
);

onMounted(() => {
  window.addEventListener('keydown', handleKeydown);
  resetAndLoad();
});

onBeforeUnmount(() => {
  disposed = true;
  uploadCancelled.value = true;
  window.removeEventListener('keydown', handleKeydown);
});
</script>

<template>
  <div class="console-backdrop" @click="emit('close')"></div>
  <aside
    class="console-drawer"
    role="dialog"
    aria-modal="true"
    :aria-label="`Files for ${workerId}`"
  >
    <header class="console-header">
      <div class="console-title-row">
        <div class="console-title-group">
          <h2 class="console-title mono">{{ workerId }}</h2>
          <StatusPill v-if="worker" :status="worker.status" />
          <span class="badge-subtle">Files</span>
        </div>
        <div class="console-header-actions">
          <button
            type="button"
            class="btn btn-ghost btn-xs"
            aria-label="Close drawer"
            @click="emit('close')"
          >
            Close
          </button>
        </div>
      </div>

      <div v-if="!workerOnline" class="alert-error console-offline-alert">
        Worker is offline. File browsing and transfers are unavailable until it reconnects.
      </div>
    </header>

    <div class="console-body">
      <div v-if="!session.canOperate" class="alert-error">
        Operator role required to browse or download worker files.
      </div>

      <template v-else>
        <div class="files-breadcrumb-bar">
          <nav class="files-breadcrumbs mono text-xs" aria-label="Directory path">
            <button
              type="button"
              class="breadcrumb-btn"
              :class="{ 'breadcrumb-active': currentPath === '' }"
              :disabled="!workerOnline || loading"
              data-testid="files-breadcrumb-root"
              @click="navigateTo('')"
            >
              workspace
            </button>
            <template v-for="(seg, idx) in pathSegments" :key="`${idx}-${seg}`">
              <span class="breadcrumb-sep">/</span>
              <button
                type="button"
                class="breadcrumb-btn"
                :class="{ 'breadcrumb-active': idx === pathSegments.length - 1 }"
                :disabled="!workerOnline || loading"
                @click="navigateTo(segmentPath(idx))"
              >
                {{ seg }}
              </button>
            </template>
          </nav>

          <button
            type="button"
            class="btn btn-secondary btn-xs"
            :disabled="!workerOnline || loading"
            data-testid="worker-files-refresh"
            @click="loadDirectory(currentPath)"
          >
            {{ loading ? 'Loading...' : 'Refresh' }}
          </button>
        </div>

        <div v-if="listError" class="alert-error console-offline-alert">{{ listError }}</div>

        <div
          v-if="truncated"
          class="console-truncated files-truncated-note"
          data-testid="worker-files-truncated"
        >
          Truncated listing: not all entries in this directory are shown.
        </div>

        <div
          v-if="!loading && !listError && sortedEntries.length === 0 && currentPath === ''"
          class="empty-state"
        >
          Workspace root is empty.
        </div>

        <div v-else class="table-wrap">
          <table class="data-table">
            <thead>
              <tr>
                <th>Name</th>
                <th>Kind</th>
                <th>Size</th>
                <th>Modified</th>
                <th class="col-actions">Actions</th>
              </tr>
            </thead>
            <tbody>
              <tr v-if="currentPath !== ''" data-testid="file-row-parent">
                <td colspan="5">
                  <button
                    type="button"
                    class="file-link-btn mono"
                    :disabled="!workerOnline || loading"
                    @click="goUp()"
                  >
                    ..
                  </button>
                </td>
              </tr>
              <tr
                v-for="entry in sortedEntries"
                :key="entry.name"
                :data-testid="`file-row-${entry.name}`"
              >
                <td>
                  <button
                    v-if="entry.kind === 'dir'"
                    type="button"
                    class="file-link-btn mono"
                    :disabled="!workerOnline || loading"
                    @click="enterDirectory(entry.name)"
                  >
                    {{ entry.name }}/
                  </button>
                  <span v-else class="mono text-sm file-name-text">{{ entry.name }}</span>
                </td>
                <td>
                  <span class="badge-subtle mono">{{ entry.kind }}</span>
                </td>
                <td class="mono text-xs">
                  {{ entry.kind === 'dir' ? '—' : formatBytes(entry.size) }}
                </td>
                <td class="text-xs">{{ formatTimestamp(entry.mtime_secs) }}</td>
                <td class="col-actions">
                  <button
                    v-if="entry.kind === 'file'"
                    type="button"
                    class="btn btn-secondary btn-xs"
                    :disabled="!workerOnline || downloadingPath === joinPath(currentPath, entry.name)"
                    :data-testid="`file-download-${entry.name}`"
                    @click="handleDownload(entry)"
                  >
                    {{
                      downloadingPath === joinPath(currentPath, entry.name)
                        ? 'Downloading...'
                        : 'Download'
                    }}
                  </button>
                </td>
              </tr>
            </tbody>
          </table>
        </div>

        <section
          v-if="canUpload"
          class="console-exec-card files-upload-card"
          data-testid="worker-files-upload-section"
        >
          <div class="console-exec-head">
            <strong class="text-sm">Upload file</strong>
            <span class="text-xs text-muted">Admin only · max 32 MiB</span>
          </div>

          <div class="files-upload-fields">
            <div class="field-group">
              <label class="field-label" for="worker-upload-file">Choose file</label>
              <input
                id="worker-upload-file"
                ref="fileInputEl"
                type="file"
                class="input"
                :disabled="!workerOnline || uploading"
                data-testid="worker-upload-input"
                @change="onFileSelected"
              />
            </div>

            <div class="field-group">
              <label class="field-label" for="worker-upload-name">Target name</label>
              <input
                id="worker-upload-name"
                v-model="targetName"
                type="text"
                class="input mono"
                placeholder="filename.ext"
                :disabled="!workerOnline || uploading"
                data-testid="worker-upload-target"
              />
            </div>
          </div>

          <div v-if="resolvedUploadPath" class="text-xs text-muted mono">
            Destination: {{ resolvedUploadPath }}
          </div>

          <div class="files-upload-controls">
            <label class="files-checkbox-label text-xs">
              <input
                v-model="overwrite"
                type="checkbox"
                :disabled="!workerOnline || uploading"
                data-testid="worker-upload-overwrite"
              />
              <span>Overwrite existing file</span>
            </label>

            <div class="action-row">
              <button
                v-if="uploading"
                type="button"
                class="btn btn-amber btn-xs"
                data-testid="worker-upload-cancel"
                @click="cancelUpload()"
              >
                Cancel
              </button>
              <button
                type="button"
                class="btn btn-primary btn-xs"
                :disabled="
                  !workerOnline ||
                  uploading ||
                  !selectedFile ||
                  !targetName.trim() ||
                  selectedFile.size > MAX_TRANSFER_BYTES
                "
                data-testid="worker-upload-submit"
                @click="startUpload()"
              >
                {{ uploading ? 'Uploading...' : 'Upload' }}
              </button>
            </div>
          </div>

          <div v-if="uploading" class="files-upload-progress">
            <div class="progress-track">
              <div class="progress-fill" :style="{ width: `${uploadPct}%` }"></div>
            </div>
            <div class="text-xs text-muted mono">
              {{ formatBytes(uploadedBytes) }} / {{ formatBytes(uploadTotalBytes) }} ({{ uploadPct }}%)
            </div>
          </div>

          <div v-if="uploadError" class="alert-error console-offline-alert">
            {{ uploadError }}
          </div>
        </section>
      </template>
    </div>
  </aside>
</template>
