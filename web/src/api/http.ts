import type {
  ApprovalResolveResponse,
  ApprovalsResponse,
  AuditQueryParams,
  AuditResponse,
  BulkCancelResponse,
  BulkExecRequest,
  BulkExecResponse,
  BulkListResponse,
  BulkSnapshotResponse,
  EnrollWorkerRequest,
  EnrollWorkerResponse,
  ReauthResponse,
  RecordingsQueryParams,
  RecordingsResponse,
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
  WorkerApproveResponse,
  WorkerFileDownloadResult,
  WorkerFilesResponse,
  WorkerFileUploadChunkRequest,
  WorkerFileUploadResponse,
  WorkerFreezeResponse,
  WorkerKillProcessRequest,
  WorkerKillProcessResponse,
  WorkerLogsResponse,
  WorkerProcessesResponse,
  WorkerRejectResponse,
  WorkerRevokeResponse,
  WorkerSessionHistoryResponse,
  WorkerSessionResumeRequest,
  WorkerSessionResumeResponse,
  WorkerSessionsResponse,
  WorkerSessionTerminateResponse,
  WorkerShellsResponse,
  WorkerShellTicketRequest,
  WorkerShellTicketResponse,
  WorkerUnfreezeResponse,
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
let stepUpHandler: ((reason: string) => Promise<void>) | null = null;
let pendingStepUp: Promise<void> | null = null;

export function setCsrfToken(token: string | undefined | null): void {
  csrfToken = token ?? '';
}

export function getCsrfToken(): string {
  return csrfToken;
}

export function registerUnauthorizedHandler(handler: () => void): void {
  onUnauthorized = handler;
}

export function registerStepUpHandler(handler: ((reason: string) => Promise<void>) | null): void {
  stepUpHandler = handler;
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

function isStepUpRequired(status: number, body: unknown): boolean {
  if (status !== 403 || !body || typeof body !== 'object') return false;
  return (body as Record<string, unknown>).step_up_required === true;
}

async function waitForStepUp(status: number, body: unknown): Promise<void> {
  const message = extractErrorMessage(status, body);
  if (!stepUpHandler) {
    throw new ApiError(status, message, body);
  }
  if (!pendingStepUp) {
    pendingStepUp = stepUpHandler(message).finally(() => {
      pendingStepUp = null;
    });
  }
  try {
    await pendingStepUp;
  } catch (err) {
    if (err instanceof ApiError) throw err;
    throw new ApiError(status, 'Step-up verification cancelled', body);
  }
}

interface RequestOptions {
  skipUnauthorized?: boolean;
  skipStepUp?: boolean;
}

async function executeWithStepUp(
  url: string,
  buildInit: () => RequestInit,
  opts: RequestOptions = {}
): Promise<{ resp: Response; errorBody?: unknown }> {
  const attempt = async (): Promise<Response> => {
    const resp = await fetch(url, buildInit());
    if (resp.status === 401 && !opts.skipUnauthorized) {
      onUnauthorized?.();
    }
    return resp;
  };

  let resp = await attempt();
  if (resp.ok) return { resp };

  const body = await parseBody(resp);
  if (!opts.skipStepUp && isStepUpRequired(resp.status, body)) {
    await waitForStepUp(resp.status, body);
    resp = await attempt();
    if (resp.ok) return { resp };
    return { resp, errorBody: await parseBody(resp) };
  }

  return { resp, errorBody: body };
}

async function requestJson<T>(
  url: string,
  buildInit: () => RequestInit,
  opts: RequestOptions = {}
): Promise<T> {
  const { resp, errorBody } = await executeWithStepUp(url, buildInit, opts);
  if (!resp.ok) {
    throw new ApiError(resp.status, extractErrorMessage(resp.status, errorBody), errorBody);
  }
  return (await parseBody(resp)) as T;
}

export async function apiGet<T>(url: string): Promise<T> {
  return requestJson<T>(
    url,
    () => ({
      method: 'GET',
      credentials: 'same-origin',
      headers: {
        Accept: 'application/json',
      },
    }),
    { skipUnauthorized: url === '/api/session', skipStepUp: url === '/api/session' }
  );
}

export async function apiPost<T>(url: string, payload: unknown = {}): Promise<T> {
  const isAuthEndpoint = url === '/api/login' || url === '/api/reauth';
  return requestJson<T>(
    url,
    () => {
      const headers: Record<string, string> = {
        'Content-Type': 'application/json',
        Accept: 'application/json',
      };
      if (csrfToken) {
        headers['X-MH-CSRF'] = csrfToken;
      }
      return {
        method: 'POST',
        credentials: 'same-origin',
        headers,
        body: JSON.stringify(payload),
      };
    },
    { skipUnauthorized: isAuthEndpoint, skipStepUp: isAuthEndpoint }
  );
}

export async function apiReauth(token: string): Promise<ReauthResponse> {
  return apiPost<ReauthResponse>('/api/reauth', { token });
}

async function apiMutate<T>(
  method: 'PUT' | 'PATCH' | 'DELETE',
  url: string,
  payload?: unknown
): Promise<T> {
  return requestJson<T>(url, () => {
    const headers: Record<string, string> = { Accept: 'application/json' };
    if (payload !== undefined) headers['Content-Type'] = 'application/json';
    if (csrfToken) headers['X-MH-CSRF'] = csrfToken;
    return {
      method,
      credentials: 'same-origin',
      headers,
      body: payload === undefined ? undefined : JSON.stringify(payload),
    };
  });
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
  const { resp, errorBody } = await executeWithStepUp(url, () => ({
    credentials: 'same-origin',
  }));

  if (!resp.ok) {
    throw new ApiError(resp.status, extractErrorMessage(resp.status, errorBody), errorBody);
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

export async function enrollWorker(payload: EnrollWorkerRequest): Promise<EnrollWorkerResponse> {
  return apiPost<EnrollWorkerResponse>('/api/enroll', payload);
}

export async function approveWorker(id: string): Promise<WorkerApproveResponse> {
  return apiPost<WorkerApproveResponse>(`/api/workers/${encodeURIComponent(id)}/approve`, {});
}

export async function rejectWorker(id: string): Promise<WorkerRejectResponse> {
  return apiPost<WorkerRejectResponse>(`/api/workers/${encodeURIComponent(id)}/reject`, {});
}

export async function freezeWorker(id: string): Promise<WorkerFreezeResponse> {
  return apiPost<WorkerFreezeResponse>(`/api/workers/${encodeURIComponent(id)}/freeze`, {});
}

export async function unfreezeWorker(id: string): Promise<WorkerUnfreezeResponse> {
  return apiPost<WorkerUnfreezeResponse>(`/api/workers/${encodeURIComponent(id)}/unfreeze`, {});
}

export async function revokeWorker(id: string): Promise<WorkerRevokeResponse> {
  return apiPost<WorkerRevokeResponse>(`/api/workers/${encodeURIComponent(id)}/revoke`, {});
}

export async function reactivateWorker(
  id: string,
  ttlSecs?: number
): Promise<EnrollWorkerResponse> {
  const payload = ttlSecs !== undefined ? { ttl_secs: ttlSecs } : {};
  return apiPost<EnrollWorkerResponse>(
    `/api/workers/${encodeURIComponent(id)}/reactivate`,
    payload
  );
}

export async function fetchApprovals(): Promise<ApprovalsResponse> {
  return apiGet<ApprovalsResponse>('/api/approvals');
}

export async function resolveApproval(
  id: string,
  allow: boolean
): Promise<ApprovalResolveResponse> {
  return apiPost<ApprovalResolveResponse>(`/api/approvals/${encodeURIComponent(id)}`, { allow });
}

export async function fetchWorkerShells(id: string): Promise<WorkerShellsResponse> {
  return apiGet<WorkerShellsResponse>(`/api/workers/${encodeURIComponent(id)}/shells`);
}

export async function requestWorkerShellTicket(
  id: string,
  payload: WorkerShellTicketRequest
): Promise<WorkerShellTicketResponse> {
  return apiPost<WorkerShellTicketResponse>(
    `/api/workers/${encodeURIComponent(id)}/shell/ticket`,
    payload
  );
}

export async function fetchWorkerProcesses(id: string): Promise<WorkerProcessesResponse> {
  return apiGet<WorkerProcessesResponse>(`/api/workers/${encodeURIComponent(id)}/processes`);
}

export async function killWorkerProcess(
  id: string,
  payload: WorkerKillProcessRequest
): Promise<WorkerKillProcessResponse> {
  return apiPost<WorkerKillProcessResponse>(
    `/api/workers/${encodeURIComponent(id)}/processes/kill`,
    payload
  );
}

export async function fetchWorkerLogs(
  id: string,
  params: { since?: number; limit?: number } = {}
): Promise<WorkerLogsResponse> {
  const qs = new URLSearchParams();
  if (params.since !== undefined) qs.set('since', String(params.since));
  if (params.limit !== undefined) qs.set('limit', String(params.limit));
  const suffix = qs.toString();
  return apiGet<WorkerLogsResponse>(
    suffix
      ? `/api/workers/${encodeURIComponent(id)}/logs?${suffix}`
      : `/api/workers/${encodeURIComponent(id)}/logs`
  );
}

export async function fetchRecordings(
  params: RecordingsQueryParams = {}
): Promise<RecordingsResponse> {
  const qs = new URLSearchParams();
  if (params.worker) qs.set('worker', params.worker);
  if (params.limit) qs.set('limit', String(params.limit));
  const suffix = qs.toString();
  return apiGet<RecordingsResponse>(suffix ? `/api/recordings?${suffix}` : '/api/recordings');
}

export async function fetchRecordingCast(id: string): Promise<string> {
  const url = `/api/recordings/${encodeURIComponent(id)}`;
  const { resp, errorBody } = await executeWithStepUp(url, () => ({
    credentials: 'same-origin',
  }));

  if (!resp.ok) {
    throw new ApiError(resp.status, extractErrorMessage(resp.status, errorBody), errorBody);
  }

  return resp.text();
}

export function recordingDownloadUrl(id: string): string {
  return `/api/recordings/${encodeURIComponent(id)}`;
}

export function formatWorkerApiError(err: unknown, fallback: string): string {
  if (err instanceof ApiError) {
    if (err.status === 409) return 'Not supported by this worker';
    if (err.status === 413) return 'File exceeds 32 MiB limit';
    return err.message;
  }
  return err instanceof Error ? err.message : fallback;
}

export async function fetchWorkerSessions(id: string): Promise<WorkerSessionsResponse> {
  return apiGet<WorkerSessionsResponse>(`/api/workers/${encodeURIComponent(id)}/sessions`);
}

export async function fetchWorkerSessionHistory(
  id: string,
  sessionId: string,
  maxBytes = 262144
): Promise<WorkerSessionHistoryResponse> {
  const qs = new URLSearchParams();
  qs.set('max_bytes', String(maxBytes));
  return apiGet<WorkerSessionHistoryResponse>(
    `/api/workers/${encodeURIComponent(id)}/sessions/${encodeURIComponent(sessionId)}?${qs.toString()}`
  );
}

export async function resumeWorkerSession(
  id: string,
  sessionId: string,
  payload: WorkerSessionResumeRequest
): Promise<WorkerSessionResumeResponse> {
  return apiPost<WorkerSessionResumeResponse>(
    `/api/workers/${encodeURIComponent(id)}/sessions/${encodeURIComponent(sessionId)}/resume`,
    payload
  );
}

export async function terminateWorkerSession(
  id: string,
  sessionId: string
): Promise<WorkerSessionTerminateResponse> {
  return apiPost<WorkerSessionTerminateResponse>(
    `/api/workers/${encodeURIComponent(id)}/sessions/${encodeURIComponent(sessionId)}/terminate`,
    {}
  );
}

export async function fetchWorkerFiles(id: string, path = ''): Promise<WorkerFilesResponse> {
  const qs = new URLSearchParams();
  qs.set('path', path);
  return apiGet<WorkerFilesResponse>(
    `/api/workers/${encodeURIComponent(id)}/files?${qs.toString()}`
  );
}

export async function downloadWorkerFile(
  id: string,
  path: string
): Promise<WorkerFileDownloadResult> {
  const qs = new URLSearchParams();
  qs.set('path', path);
  const url = `/api/workers/${encodeURIComponent(id)}/files/download?${qs.toString()}`;
  const { resp, errorBody } = await executeWithStepUp(url, () => ({
    method: 'GET',
    credentials: 'same-origin',
  }));

  if (!resp.ok) {
    throw new ApiError(resp.status, extractErrorMessage(resp.status, errorBody), errorBody);
  }

  const sha256 = resp.headers.get('X-Content-SHA256');
  const blob = await resp.blob();
  const segments = path.split('/').filter(Boolean);
  const filename = segments[segments.length - 1] ?? 'download';
  return {
    blob,
    sha256,
    size: blob.size,
    filename,
  };
}

export async function uploadWorkerFileChunk(
  id: string,
  payload: WorkerFileUploadChunkRequest
): Promise<WorkerFileUploadResponse> {
  return apiPost<WorkerFileUploadResponse>(
    `/api/workers/${encodeURIComponent(id)}/files/upload`,
    payload
  );
}
