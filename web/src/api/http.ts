import type {
  AuditQueryParams,
  AuditResponse,
  BulkCancelResponse,
  BulkExecRequest,
  BulkExecResponse,
  BulkListResponse,
  BulkSnapshotResponse,
  RunbookDeleteResponse,
  RunbookPayload,
  RunbookResponse,
  RunbookRunRequest,
  RunbookRunResponse,
  RunbooksResponse,
  TaskDetailResponse,
  TaskRerunResponse,
  TasksQueryParams,
  TasksResponse,
} from '@/types/api';

export class ApiError extends Error {
  status: number;
  body: unknown;

  constructor(status: number, message: string, body?: unknown) {
    super(message);
    this.name = 'ApiError';
    this.status = status;
    this.body = body;
  }
}

let csrfToken = '';
let onUnauthorized: (() => void) | null = null;

export function setCsrfToken(token: string | undefined | null): void {
  csrfToken = token ?? '';
}

export function getCsrfToken(): string {
  return csrfToken;
}

export function registerUnauthorizedHandler(handler: () => void): void {
  onUnauthorized = handler;
}

async function parseBody(resp: Response): Promise<unknown> {
  const text = await resp.text();
  if (!text) return null;
  try {
    return JSON.parse(text) as unknown;
  } catch {
    return text;
  }
}

function extractErrorMessage(status: number, body: unknown): string {
  if (body && typeof body === 'object') {
    const rec = body as Record<string, unknown>;
    if (typeof rec.error === 'string' && rec.error) return rec.error;
    if (typeof rec.message === 'string' && rec.message) return rec.message;
  }
  if (typeof body === 'string' && body.trim()) return body.trim();
  return `Request failed with status ${status}`;
}

export async function apiGet<T>(url: string): Promise<T> {
  const resp = await fetch(url, {
    method: 'GET',
    credentials: 'same-origin',
    headers: {
      Accept: 'application/json',
    },
  });

  if (resp.status === 401 && url !== '/api/session') {
    onUnauthorized?.();
  }

  const body = await parseBody(resp);
  if (!resp.ok) {
    throw new ApiError(resp.status, extractErrorMessage(resp.status, body), body);
  }
  return body as T;
}

export async function apiPost<T>(url: string, payload: unknown = {}): Promise<T> {
  const headers: Record<string, string> = {
    'Content-Type': 'application/json',
    Accept: 'application/json',
  };
  if (csrfToken) {
    headers['X-MH-CSRF'] = csrfToken;
  }

  const resp = await fetch(url, {
    method: 'POST',
    credentials: 'same-origin',
    headers,
    body: JSON.stringify(payload),
  });

  if (resp.status === 401 && url !== '/api/login') {
    onUnauthorized?.();
  }

  const body = await parseBody(resp);
  if (!resp.ok) {
    throw new ApiError(resp.status, extractErrorMessage(resp.status, body), body);
  }
  return body as T;
}

async function apiMutate<T>(
  method: 'PUT' | 'PATCH' | 'DELETE',
  url: string,
  payload?: unknown
): Promise<T> {
  const headers: Record<string, string> = { Accept: 'application/json' };
  if (payload !== undefined) headers['Content-Type'] = 'application/json';
  if (csrfToken) headers['X-MH-CSRF'] = csrfToken;

  const resp = await fetch(url, {
    method,
    credentials: 'same-origin',
    headers,
    body: payload === undefined ? undefined : JSON.stringify(payload),
  });

  if (resp.status === 401) {
    onUnauthorized?.();
  }

  const body = await parseBody(resp);
  if (!resp.ok) {
    throw new ApiError(resp.status, extractErrorMessage(resp.status, body), body);
  }
  return body as T;
}

export function apiPut<T>(url: string, payload: unknown): Promise<T> {
  return apiMutate<T>('PUT', url, payload);
}

export function apiPatch<T>(url: string, payload: unknown): Promise<T> {
  return apiMutate<T>('PATCH', url, payload);
}

export function apiDelete<T>(url: string): Promise<T> {
  return apiMutate<T>('DELETE', url);
}

export async function fetchAudit(params: AuditQueryParams = {}): Promise<AuditResponse> {
  const qs = new URLSearchParams();
  if (params.limit) qs.set('limit', String(params.limit));
  if (params.action) qs.set('action', params.action);
  if (params.q) qs.set('q', params.q);
  if (params.outcome) qs.set('outcome', params.outcome);
  if (params.before !== undefined) qs.set('before', String(params.before));
  const suffix = qs.toString();
  return apiGet<AuditResponse>(suffix ? `/api/audit?${suffix}` : '/api/audit');
}

export async function fetchTasks(params: TasksQueryParams = {}): Promise<TasksResponse> {
  const qs = new URLSearchParams();
  if (params.kind) qs.set('kind', params.kind);
  if (params.status) qs.set('status', params.status);
  if (params.worker) qs.set('worker', params.worker);
  if (params.q) qs.set('q', params.q);
  if (params.before !== undefined) qs.set('before', String(params.before));
  if (params.limit) qs.set('limit', String(params.limit));
  const suffix = qs.toString();
  return apiGet<TasksResponse>(suffix ? `/api/tasks?${suffix}` : '/api/tasks');
}

export async function fetchTask(id: string): Promise<TaskDetailResponse> {
  return apiGet<TaskDetailResponse>(`/api/tasks/${encodeURIComponent(id)}`);
}

export async function fetchTaskOutput(id: string): Promise<string> {
  const url = `/api/tasks/${encodeURIComponent(id)}/output`;
  const resp = await fetch(url, { credentials: 'same-origin' });

  if (resp.status === 401) {
    onUnauthorized?.();
  }

  if (!resp.ok) {
    const body = await parseBody(resp);
    throw new ApiError(resp.status, extractErrorMessage(resp.status, body), body);
  }

  return resp.text();
}

export async function rerunTask(id: string): Promise<TaskRerunResponse> {
  return apiPost<TaskRerunResponse>(`/api/tasks/${encodeURIComponent(id)}/rerun`, {});
}

export async function startBulkExec(payload: BulkExecRequest): Promise<BulkExecResponse> {
  return apiPost<BulkExecResponse>('/api/exec', payload);
}

export async function fetchBulkExecs(): Promise<BulkListResponse> {
  return apiGet<BulkListResponse>('/api/exec');
}

export async function fetchBulkExec(id: string): Promise<BulkSnapshotResponse> {
  return apiGet<BulkSnapshotResponse>(`/api/exec/${encodeURIComponent(id)}`);
}

export async function cancelBulkExec(id: string): Promise<BulkCancelResponse> {
  return apiPost<BulkCancelResponse>(`/api/exec/${encodeURIComponent(id)}/cancel`, {});
}

export async function fetchRunbooks(): Promise<RunbooksResponse> {
  return apiGet<RunbooksResponse>('/api/runbooks');
}

export async function createRunbook(payload: RunbookPayload): Promise<RunbookResponse> {
  return apiPost<RunbookResponse>('/api/runbooks', payload);
}

export async function updateRunbook(id: string, payload: RunbookPayload): Promise<RunbookResponse> {
  return apiPut<RunbookResponse>(`/api/runbooks/${encodeURIComponent(id)}`, payload);
}

export async function deleteRunbook(id: string): Promise<RunbookDeleteResponse> {
  return apiDelete<RunbookDeleteResponse>(`/api/runbooks/${encodeURIComponent(id)}`);
}

export async function runRunbook(
  id: string,
  payload: RunbookRunRequest
): Promise<RunbookRunResponse> {
  return apiPost<RunbookRunResponse>(`/api/runbooks/${encodeURIComponent(id)}/run`, payload);
}
