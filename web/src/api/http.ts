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
  InventoryQueryParams,
  InventoryResponse,
  ClaimedProvision,
  MainAnswerAskRequest,
  MainDesignsResponse,
  MainHandoffsResponse,
  MainHistoryResponse,
  MainMemoryResponse,
  MainStatusResponse,
  NetPolicy,
  PodmanPolicy,
  Project,
  ProjectDeleteResponse,
  ProjectNetPolicyResponse,
  ProjectPodmanPolicyResponse,
  ProjectSpec,
  ProjectsResponse,
  ProvisionListResponse,
  ProvisionRequest,
  ReauthRequest,
  ReauthResponse,
  RecordingsQueryParams,
  RecordingsResponse,
  RoleCandidatesResponse,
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
  TelegramStatusResponse,
  TelegramTestRequest,
  TelegramTestResponse,
  TelegramUpdatePayload,
  TotpConfirmResponse,
  TotpDisableRequest,
  TotpDisableResponse,
  TotpEnrollResponse,
  TotpStatusResponse,
  UsageQueryParams,
  UsageResponse,
  WorkerApproveResponse,
  WorkerFileDownloadResult,
  WorkerFilesResponse,
  WorkerFileUploadChunkRequest,
  WorkerFileUploadResponse,
  WorkerFreezeResponse,
  WorkerInventoryRefreshResponse,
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
  AccountStrategy,
  AccountStrategyResponse,
  AccountsResponse,
  MainConfig,
  MainConfigPatch,
  MainModeRequest,
  MainSchedulesResponse,
  PairingApproveRequest,
  PairingsResponse,
  ServerSettingsPatch,
  ServerSettingsView,
  SkillDeleteResponse,
  SkillEntry,
  SkillPutRequest,
  SkillsResponse,
} from '@/types/api';

export class ApiError extends Error {
  status: number;
  body: unknown;
  retryAfterSecs?: number;

  constructor(status: number, message: string, body?: unknown, retryAfterSecs?: number) {
    super(message);
    this.name = 'ApiError';
    this.status = status;
    this.body = body;
    this.retryAfterSecs = retryAfterSecs;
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

function parseRetryAfterSecs(resp: Response | undefined, body: unknown): number | undefined {
  const headerVal = resp?.headers.get('Retry-After');
  if (headerVal) {
    const parsed = Number.parseInt(headerVal.trim(), 10);
    if (Number.isFinite(parsed) && parsed > 0) return parsed;
  }
  if (body && typeof body === 'object') {
    const raw = (body as Record<string, unknown>).retry_after;
    if (typeof raw === 'number' && Number.isFinite(raw) && raw > 0) {
      return Math.ceil(raw);
    }
  }
  return undefined;
}

function extractErrorMessage(status: number, body: unknown, retryAfterSecs?: number): string {
  let base = '';
  if (body && typeof body === 'object') {
    const rec = body as Record<string, unknown>;
    if (typeof rec.error === 'string' && rec.error) base = rec.error;
    else if (typeof rec.message === 'string' && rec.message) base = rec.message;
  } else if (typeof body === 'string' && body.trim()) {
    base = body.trim();
  }

  if (status === 429) {
    const waitText = retryAfterSecs ? ` Please wait ${retryAfterSecs}s and try again.` : ' Please wait and try again.';
    if (!base) {
      return `Rate limit exceeded.${waitText}`;
    }
    if (retryAfterSecs && !/\b\d+\s*s\b/i.test(base)) {
      return `${base}.${waitText}`;
    }
    return base;
  }

  return base || `Request failed with status ${status}`;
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
    const retryAfterSecs = resp.status === 429 ? parseRetryAfterSecs(resp, errorBody) : undefined;
    throw new ApiError(
      resp.status,
      extractErrorMessage(resp.status, errorBody, retryAfterSecs),
      errorBody,
      retryAfterSecs
    );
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

export async function apiReauth(payload: ReauthRequest | string): Promise<ReauthResponse> {
  const req: ReauthRequest = typeof payload === 'string' ? { token: payload } : payload;
  const body: Record<string, unknown> = {};
  if (req.token !== undefined && req.token !== '') body.token = req.token;
  if (req.totp_code !== undefined && req.totp_code.trim() !== '') {
    body.totp_code = req.totp_code.trim();
  }
  if (req.recovery_code !== undefined && req.recovery_code.trim() !== '') {
    body.recovery_code = req.recovery_code.trim();
  }
  if (req.remember_session !== undefined) {
    body.remember_session = Boolean(req.remember_session);
  }
  return apiPost<ReauthResponse>('/api/reauth', body);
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
    const retryAfterSecs = resp.status === 429 ? parseRetryAfterSecs(resp, errorBody) : undefined;
    throw new ApiError(
      resp.status,
      extractErrorMessage(resp.status, errorBody, retryAfterSecs),
      errorBody,
      retryAfterSecs
    );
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
    const retryAfterSecs = resp.status === 429 ? parseRetryAfterSecs(resp, errorBody) : undefined;
    throw new ApiError(
      resp.status,
      extractErrorMessage(resp.status, errorBody, retryAfterSecs),
      errorBody,
      retryAfterSecs
    );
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
    const retryAfterSecs = resp.status === 429 ? parseRetryAfterSecs(resp, errorBody) : undefined;
    throw new ApiError(
      resp.status,
      extractErrorMessage(resp.status, errorBody, retryAfterSecs),
      errorBody,
      retryAfterSecs
    );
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

// ---------------------------------------------------------------- RMM Inventory

export async function apiInventory(params: InventoryQueryParams = {}): Promise<InventoryResponse> {
  const qs = new URLSearchParams();
  if (params.selector?.trim()) qs.set('selector', params.selector.trim());
  if (params.view === 'software') qs.set('view', 'software');
  const suffix = qs.toString();
  return apiGet<InventoryResponse>(suffix ? `/api/inventory?${suffix}` : '/api/inventory');
}

export function apiInventoryCsvUrl(params: InventoryQueryParams = {}): string {
  const qs = new URLSearchParams();
  qs.set('format', 'csv');
  if (params.selector?.trim()) qs.set('selector', params.selector.trim());
  if (params.view === 'software') qs.set('view', 'software');
  return `/api/inventory?${qs.toString()}`;
}

export async function apiRefreshWorkerInventory(
  id: string
): Promise<WorkerInventoryRefreshResponse> {
  return apiPost<WorkerInventoryRefreshResponse>(
    `/api/workers/${encodeURIComponent(id)}/inventory`,
    {}
  );
}

// ---------------------------------------------------------------- Usage Aggregates

export async function apiUsage(params: UsageQueryParams = {}): Promise<UsageResponse> {
  const qs = new URLSearchParams();
  if (params.group_by) qs.set('group_by', params.group_by);
  if (params.from !== undefined && Number.isFinite(params.from)) {
    qs.set('from', String(Math.max(0, Math.floor(params.from))));
  }
  if (params.to !== undefined && Number.isFinite(params.to)) {
    qs.set('to', String(Math.max(0, Math.floor(params.to))));
  }
  const suffix = qs.toString();
  return apiGet<UsageResponse>(suffix ? `/api/usage?${suffix}` : '/api/usage');
}

// ---------------------------------------------------------------- Telegram Bot Bridge

export async function apiGetTelegram(): Promise<TelegramStatusResponse> {
  return apiGet<TelegramStatusResponse>('/api/telegram');
}

export async function apiUpdateTelegram(
  payload: TelegramUpdatePayload
): Promise<TelegramStatusResponse> {
  return apiPut<TelegramStatusResponse>('/api/telegram', payload);
}

export async function apiTestTelegram(
  payload: TelegramTestRequest = {}
): Promise<TelegramTestResponse> {
  const body: Record<string, unknown> = {};
  if (typeof payload.chat_id === 'number' && Number.isFinite(payload.chat_id)) {
    body.chat_id = Math.trunc(payload.chat_id);
  }
  return apiPost<TelegramTestResponse>('/api/telegram/test', body);
}

// ---------------------------------------------------------------- TOTP 2FA

export async function apiTotpStatus(): Promise<TotpStatusResponse> {
  return apiGet<TotpStatusResponse>('/api/totp/status');
}

export async function apiTotpEnroll(): Promise<TotpEnrollResponse> {
  return apiPost<TotpEnrollResponse>('/api/totp/enroll', {});
}

export async function apiTotpConfirm(code: string): Promise<TotpConfirmResponse> {
  return apiPost<TotpConfirmResponse>('/api/totp/confirm', { code: code.trim() });
}

export async function apiTotpDisable(
  payload: TotpDisableRequest
): Promise<TotpDisableResponse> {
  const body: Record<string, unknown> = {};
  if (payload.code?.trim()) body.code = payload.code.trim();
  if (payload.recovery_code?.trim()) body.recovery_code = payload.recovery_code.trim();
  return apiPost<TotpDisableResponse>('/api/totp/disable', body);
}

// ---------------------------------------------------------------- Main Agent

export function apiMainStatus(): Promise<MainStatusResponse> {
  return apiGet<MainStatusResponse>('/api/main/prompt');
}

export function apiMainHistory(): Promise<MainHistoryResponse> {
  return apiGet<MainHistoryResponse>('/api/main/history');
}

export function apiMainMemory(): Promise<MainMemoryResponse> {
  return apiGet<MainMemoryResponse>('/api/main/memory');
}

export function apiMainHandoffs(): Promise<MainHandoffsResponse> {
  return apiGet<MainHandoffsResponse>('/api/main/handoffs');
}

export function apiMainDesigns(): Promise<MainDesignsResponse> {
  return apiGet<MainDesignsResponse>('/api/main/designs');
}

export function apiMainPrompt(
  text: string,
  mode: 'queue' | 'steer' = 'queue'
): Promise<MainPromptResponse> {
  return apiPost<MainPromptResponse>('/api/main/prompt', { text, mode });
}

export function apiMainQueue(): Promise<MainQueueResponse> {
  return apiGet<MainQueueResponse>('/api/main/queue');
}

export function apiMainQueueClear(): Promise<{ cleared: number }> {
  return apiDelete<{ cleared: number }>('/api/main/queue');
}

export function apiMainQueueDrop(id: number): Promise<{ dropped: boolean }> {
  return apiDelete<{ dropped: boolean }>(`/api/main/queue/${encodeURIComponent(String(id))}`);
}

export function apiMainCancel(): Promise<{ cancelled: boolean }> {
  return apiPost<{ cancelled: boolean }>('/api/main/cancel', {});
}

export function apiMainApprove(reqId: string, allow: boolean): Promise<{ resolved: boolean }> {
  return apiPost<{ resolved: boolean }>('/api/main/approve', { req_id: reqId, allow });
}

export function apiMainAnswerAsk(
  askId: string,
  payload: MainAnswerAskRequest
): Promise<{ answered: boolean }> {
  return apiPost<{ answered: boolean }>(`/api/main/ask/${encodeURIComponent(askId)}`, payload);
}

// ---------------------------------------------------------------- Projects

export function apiListProjects(): Promise<ProjectsResponse> {
  return apiGet<ProjectsResponse>('/api/projects');
}

export function apiCreateProject(spec: ProjectSpec): Promise<Project> {
  return apiPost<Project>('/api/projects', spec);
}

export function apiUpdateProject(id: string, spec: ProjectSpec): Promise<Project> {
  return apiPut<Project>(`/api/projects/${encodeURIComponent(id)}`, spec);
}

export function apiDeleteProject(id: string): Promise<ProjectDeleteResponse> {
  return apiDelete<ProjectDeleteResponse>(`/api/projects/${encodeURIComponent(id)}`);
}

export function setProjectNetPolicy(
  id: string,
  net_policy: NetPolicy
): Promise<ProjectNetPolicyResponse> {
  return apiPut<ProjectNetPolicyResponse>(
    `/api/projects/${encodeURIComponent(id)}/escape/net_policy`,
    { net_policy }
  );
}

export function setProjectPodmanPolicy(
  id: string,
  podman_policy: PodmanPolicy
): Promise<ProjectPodmanPolicyResponse> {
  return apiPut<ProjectPodmanPolicyResponse>(
    `/api/projects/${encodeURIComponent(id)}/escape/podman_policy`,
    { podman_policy }
  );
}

// ---------------------------------------------------------------- Provisioning

export function apiListProvisions(): Promise<ProvisionListResponse> {
  return apiGet<ProvisionListResponse>('/api/provision');
}

export function apiApproveProvision(id: string, paramsHash: string): Promise<ProvisionRequest> {
  return apiPost<ProvisionRequest>(`/api/provision/${encodeURIComponent(id)}/approve`, {
    params_hash: paramsHash,
  });
}

export function apiDenyProvision(id: string, paramsHash: string): Promise<ProvisionRequest> {
  return apiPost<ProvisionRequest>(`/api/provision/${encodeURIComponent(id)}/deny`, {
    params_hash: paramsHash,
  });
}

/** The install command exists only in this HTTP response body. */
export function apiClaimProvision(id: string): Promise<ClaimedProvision> {
  return apiPost<ClaimedProvision>(`/api/provision/${encodeURIComponent(id)}/claim`, {});
}

// ---------------------------------------------------------------- Accounts & Quotas

/** `refresh=true` asks the server to bypass its 60 s cache (server allows ~15 s between refreshes). */
export function fetchAccounts(refresh = false): Promise<AccountsResponse> {
  return apiGet<AccountsResponse>(refresh ? '/api/accounts?refresh=1' : '/api/accounts');
}

export function updateAccountStrategy(
  strategy: AccountStrategy
): Promise<AccountStrategyResponse> {
  return apiPatch<AccountStrategyResponse>('/api/accounts/strategy', { strategy });
}

export function fetchRoleCandidates(): Promise<RoleCandidatesResponse> {
  return apiGet<RoleCandidatesResponse>('/api/roles');
}

export function updateRoleCandidates(
  candidates: Record<string, string[]>
): Promise<RoleCandidatesResponse> {
  return apiPut<RoleCandidatesResponse>('/api/roles', { candidates });
}

// ---------------------------------------------------------------- Pairing

export function fetchPairings(): Promise<PairingsResponse> {
  return apiGet<PairingsResponse>('/api/pairings');
}

/**
 * Approves a pending pairing by id. `pair_code` is required: the human types it from the
 * worker's screen. The response shape is not part of the published contract, so callers
 * should refetch `fetchPairings()` instead of reading the result.
 */
export function approvePairing(id: string, payload: PairingApproveRequest): Promise<unknown> {
  return apiPost<unknown>(`/api/pairings/${encodeURIComponent(id)}/approve`, payload);
}

export function denyPairing(id: string): Promise<unknown> {
  return apiPost<unknown>(`/api/pairings/${encodeURIComponent(id)}/deny`, {});
}

// ---------------------------------------------------------------- Main Agent Config & Schedules

export function fetchMainConfig(): Promise<MainConfig> {
  return apiGet<MainConfig>('/api/main/config');
}

/**
 * `confirm` must match `mode` (`"auto-all"` or `"full-auto"`) for dangerous modes; it is omitted otherwise.
 * Return type is assumed to be the updated `MainConfig`; verify against the server response.
 */
export function setMainMode(mode: string, confirm?: string): Promise<MainConfig> {
  const payload: MainModeRequest = confirm === undefined ? { mode } : { mode, confirm };
  return apiPut<MainConfig>('/api/main/mode', payload);
}

/** Return type is assumed to be the updated `MainConfig`; verify against the server response. */
export function patchMainConfig(patch: MainConfigPatch): Promise<MainConfig> {
  return apiPatch<MainConfig>('/api/main/config', patch);
}

export function fetchMainSchedules(): Promise<MainSchedulesResponse> {
  return apiGet<MainSchedulesResponse>('/api/main/schedules');
}

export async function cancelMainSchedule(id: string): Promise<void> {
  await apiDelete<unknown>(`/api/main/schedules/${encodeURIComponent(id)}`);
}

// ---------------------------------------------------------------- Server Settings

export function fetchServerSettings(): Promise<ServerSettingsView> {
  return apiGet<ServerSettingsView>('/api/settings');
}

/**
 * Partial update. Lowering security needs step-up (handled by the step-up handler).
 * Return type is assumed to match the GET view; verify against the server response.
 */
export function patchServerSettings(patch: ServerSettingsPatch): Promise<ServerSettingsView> {
  return apiPatch<ServerSettingsView>('/api/settings', patch);
}

// ---------------------------------------------------------------- Skills

export function listMainSkills(): Promise<SkillsResponse> {
  return apiGet<SkillsResponse>('/api/main/skills');
}

export function putMainSkill(name: string, body: string | SkillPutRequest): Promise<SkillEntry> {
  const payload: SkillPutRequest = typeof body === 'string' ? { content: body } : body;
  return apiPut<SkillEntry>(`/api/main/skills/${encodeURIComponent(name)}`, payload);
}

export function deleteMainSkill(name: string): Promise<SkillDeleteResponse> {
  return apiDelete<SkillDeleteResponse>(`/api/main/skills/${encodeURIComponent(name)}`);
}

export function listProjectSkills(projectId: string): Promise<SkillsResponse> {
  return apiGet<SkillsResponse>(`/api/projects/${encodeURIComponent(projectId)}/skills`);
}

export function putProjectSkill(
  projectId: string,
  name: string,
  body: string | SkillPutRequest
): Promise<SkillEntry> {
  const payload: SkillPutRequest = typeof body === 'string' ? { content: body } : body;
  return apiPut<SkillEntry>(
    `/api/projects/${encodeURIComponent(projectId)}/skills/${encodeURIComponent(name)}`,
    payload
  );
}

export function deleteProjectSkill(projectId: string, name: string): Promise<SkillDeleteResponse> {
  return apiDelete<SkillDeleteResponse>(
    `/api/projects/${encodeURIComponent(projectId)}/skills/${encodeURIComponent(name)}`
  );
}

export const fetchMainSkills = listMainSkills;
export const fetchProjectSkills = listProjectSkills;
