export type AdminLevel = 'viewer' | 'operator' | 'admin';
export type ShellRecordingPolicy = 'off' | 'optional' | 'required';

export interface SessionResponse {
  authenticated: boolean;
  csrf?: string;
  level?: AdminLevel | null;
  token_name?: string | null;
  step_up_remaining_secs?: number;
  shell_recording?: ShellRecordingPolicy;
  sso_enabled?: boolean;
  totp_enrolled?: boolean;
  is_sso?: boolean;
}

export interface LoginResponse {
  ok: boolean;
  csrf: string;
  level?: AdminLevel | null;
  step_up_remaining_secs?: number;
  shell_recording?: ShellRecordingPolicy;
}

export interface ReauthRequest {
  token?: string;
  totp_code?: string;
  recovery_code?: string;
  remember_session?: boolean;
}

export interface ReauthResponse {
  ok: boolean;
  remember_session?: boolean;
  step_up_remaining_secs: number;
}

export interface Overview {
  workers: number;
  clients: number;
  controllers: number;
  tokens_active: number;
  tokens_frozen: number;
  tokens_revoked: number;
  workers_known?: number;
  workers_offline?: number;
  workers_version_mismatch?: number;
  server_version?: string;
  acp: {
    active: number;
    max: number;
  };
}

export interface ConnView {
  conn_id: number;
  kind: 'worker' | 'client' | 'ctl' | string;
  label: string;
  peer: string;
  cwd: string | null;
  backend: string | null;
  worker_id: string | null;
  task_id: string | null;
  token_id: string;
  token_name: string;
  connected_secs: number;
  status: string;
  rtt_ms: number | null;
  tags: string[];
  os: string | null;
  arch: string | null;
  permission: string | null;
  active_tasks: number;
  inflight: number;
}

export type TokenRole = 'worker' | 'client' | 'ctl' | 'admin';
export type TokenStatus = 'active' | 'frozen' | 'revoked';
export type TokenSource = 'managed' | 'cli' | string;

export interface TokenScope {
  workers: string[];
  actions: string[];
  tools?: string[];
}

export interface CreateTokenOptions {
  ttl_secs?: number | null;
  scope?: TokenScope;
  admin_level?: AdminLevel;
  max_uses?: number | null;
  debug_unlimited?: boolean;
  activation?: boolean;
  allowed_tags?: string[];
  require_approval?: boolean;
}

export interface TokenView {
  id: string;
  name: string;
  role: TokenRole | string;
  status: TokenStatus | string;
  source: TokenSource;
  created_at: number;
  last_used_at: number | null;
  last_used_peer: string | null;
  active_connections: number;
  connected_ids: string[];
  expires_at?: number | null;
  expired?: boolean;
  scope?: TokenScope | null;
  admin_level?: AdminLevel | null;
  enroll?: boolean;
  bound_worker?: string | null;
  max_uses?: number | null;
  uses_count?: number;
  remaining_uses?: number | null;
  exhausted?: boolean;
  debug_unlimited?: boolean;
  activation?: boolean;
  allowed_tags?: string[];
  reactivate_worker_id?: string | null;
}

export interface CreateTokenResponse {
  token: TokenView;
  secret: string;
}

export interface TokenActionResponse {
  token: TokenView;
  kicked?: number;
}

export interface ModelInfo {
  id: string;
  name: string;
  description?: string | null;
  reasoning_levels?: string[];
}

export interface BackendInfo {
  id: string;
  display_name: string;
  default_reasoning_levels?: string[];
  models: ModelInfo[];
}

export interface PendingApproval {
  req_id: string;
  tool: string;
  summary: string;
  args: unknown;
  required_level?: AdminLevel;
}

export interface AgentStatus {
  busy: boolean;
  backend: string;
  model: string | null;
  reasoning: string | null;
  has_live_config?: boolean;
  available_models: ModelInfo[];
  available_reasoning: ModelInfo[];
  pending_approvals: PendingApproval[];
  turn_started_at_ms?: number | null;
}

export interface AgentConfigResponse {
  backends: BackendInfo[];
  reasoning_levels?: string[];
  status: AgentStatus;
}

export type AgentEventPayload =
  | { kind: 'reset' }
  | { kind: 'user'; text: string }
  | { kind: 'turn_start'; backend?: string; prompt?: string }
  | { kind: 'agent'; text: string }
  | { kind: 'thought'; text: string }
  | {
      kind: 'tool_call';
      id: string;
      title: string;
      status: string;
    }
  | {
      kind: 'tool_update';
      id: string;
      title?: string | null;
      status?: string | null;
      output?: string | null;
    }
  | {
      kind: 'tool';
      name: string;
      summary: string;
      is_error?: boolean;
    }
  | {
      kind: 'approval_request';
      req_id: string;
      tool: string;
      summary: string;
      args: unknown;
      required_level?: AdminLevel;
    }
  | {
      kind: 'approval_resolved';
      req_id: string;
      allowed: boolean;
    }
  | {
      kind: 'token_secret';
      id: string;
      name: string;
      role: string;
      secret?: string;
      redacted?: boolean;
    }
  | { kind: 'blocked'; title: string }
  | { kind: 'status'; text: string }
  | { kind: 'config_updated'; status: AgentStatus }
  | { kind: 'error'; text?: string; message?: string; error?: string }
  | { kind: 'turn_done'; ok?: boolean; stop_reason?: string; error?: string }
  | { kind: string; [key: string]: unknown };

export interface AgentStreamEnvelope {
  id: number;
  ts_ms?: number;
  turn?: number;
  payload: AgentEventPayload;
}

export type MessagePart =
  | { kind: 'text'; text: string }
  | { kind: 'thought'; text: string }
  | {
      kind: 'tool_call';
      id: string;
      title: string;
      status: string;
      output?: string | null;
    }
  | {
      kind: 'tool';
      name: string;
      summary: string;
      is_error: boolean;
    }
  | {
      kind: 'approval_request';
      req_id: string;
      tool: string;
      summary: string;
      args: unknown;
      required_level?: AdminLevel;
      resolved?: boolean;
      allowed?: boolean;
      note?: string;
    }
  | {
      kind: 'token_secret';
      id: string;
      name: string;
      role: string;
      secret?: string;
      redacted: boolean;
    }
  | { kind: 'blocked'; title: string }
  | { kind: 'status'; text: string }
  | { kind: 'error'; text: string };

export interface ChatMessage {
  uid: string;
  role: 'user' | 'assistant';
  turn: number;
  tsMs: number;
  open: boolean;
  parts: MessagePart[];
}

export interface SecretPayload {
  id: string;
  name: string;
  role: string;
  secret: string;
}

export type AuditOutcome = 'ok' | 'error' | 'denied';

export interface AuditActor {
  token_id?: string;
  token_name?: string;
  role?: string;
  peer?: string;
}

export interface AuditRecord {
  seq: number;
  ts_ms: number;
  action: string;
  outcome: AuditOutcome;
  actor: AuditActor;
  target?: string;
  detail?: unknown;
  error?: string;
}

export interface AuditResponse {
  records: AuditRecord[];
  path: string | null;
  write_errors: number;
}

export interface AuditQueryParams {
  limit?: number;
  action?: string;
  q?: string;
  outcome?: AuditOutcome | '';
  before?: number;
}

export type WorkerControlAction = 'drain' | 'undrain' | 'shutdown' | 'restart';

export type WorkerHealthLevel = 'ok' | 'warn' | 'crit';

export interface WorkerHealth {
  load?: [number, number, number];
  cpus?: number;
  mem_total_bytes?: number;
  mem_available_bytes?: number;
  disk_free_bytes?: number;
  disk_total_bytes?: number;
  uptime_secs?: number;
  worker_uptime_secs?: number;
  acp_tasks?: number;
  execs?: number;
}

/** One heartbeat sample for the dashboard sparklines. */
export interface HealthSample {
  ts: number;
  cpu_load: number;
  mem_pct: number;
  disk_pct: number;
}

export interface WorkerInventoryView {
  health_history?: HealthSample[];
  id: string;
  /** online | busy | degraded | offline */
  status: string;
  online: boolean;
  hostname: string;
  os: string;
  arch: string;
  version: string;
  version_mismatch: boolean;
  /** Effective tags (hello tags minus removed, plus extra). */
  tags: string[];
  hello_tags: string[];
  extra_tags: string[];
  removed_tags: string[];
  notes: string;
  last_peer: string;
  first_seen: number;
  last_seen: number;
  offline_secs: number | null;
  total_connected_secs: number;
  last_disconnect_reason: string | null;
  connected_secs: number | null;
  rtt_ms: number | null;
  active_tasks: number;
  inflight: number;
  draining: boolean;
  control: boolean;
  prompt: boolean;
  permission: string | null;
  cwd: string | null;
  token_name: string | null;
  allow_outside_workspace?: boolean;
  shell_pty?: boolean;
  shell_reattach?: boolean;
  introspect?: boolean;
  sessions?: boolean;
  files?: boolean;
  upload?: boolean;
  health?: WorkerHealth | null;
  health_level?: WorkerHealthLevel | null;
  health_age_secs?: number | null;
  approved?: boolean;
  pending_since?: number | null;
  has_identity?: boolean;
  identity_status?: 'active' | 'frozen' | 'revoked';
  activated_by_token_id?: string | null;
  activated_by_token_name?: string | null;
  approved_tags?: string[] | null;
}

export interface WorkersResponse {
  server_version: string;
  persistent: boolean;
  workers: WorkerInventoryView[];
}

export interface EnrollWorkerRequest {
  name?: string;
  ttl_secs?: number | null;
  max_uses?: number | null;
  tags?: string[];
  debug_unlimited?: boolean;
  require_approval?: boolean;
}

export interface EnrollWorkerResponse {
  token: TokenView;
  secret: string;
  command: string;
  expires_at: number | null;
  max_uses?: number | null;
  debug_unlimited?: boolean;
}

export interface WorkerFreezeResponse {
  worker: WorkerInventoryView;
  kicked?: number;
}

export interface WorkerUnfreezeResponse {
  worker: WorkerInventoryView;
}

export interface WorkerRevokeResponse {
  worker: WorkerInventoryView;
  kicked?: number;
}

export interface WorkerApproveResponse {
  worker: WorkerInventoryView;
}

export interface WorkerRejectResponse {
  rejected: boolean;
}

export type WorkerShellMode = 'open' | 'reattach' | 'shadow';

export interface WorkerShellView {
  shell_id: string;
  worker_id: string;
  owner_name: string;
  attached: boolean;
  detached_since_ms: number | null;
  started_ms: number;
  sandbox: string;
  viewers: number;
}

export interface WorkerShellsResponse {
  shells: WorkerShellView[];
}

export interface WorkerShellTicketRequest {
  cols: number;
  rows: number;
  record?: boolean;
  reattach?: string;
  shadow?: string;
}

export interface WorkerShellTicketResponse {
  ticket: string;
  expires_in: number;
  ws_path: string;
  mode?: WorkerShellMode;
}

export type WorkerShellServerMessage =
  | {
      type: 'hello';
      shell_id: string;
      sandbox?: string;
      worker: string;
      recording?: boolean;
      reattached?: boolean;
      shadow?: boolean;
      read_only?: boolean;
    }
  | {
      type: 'exit';
      code?: number | null;
      reason?: string | null;
    }
  | {
      type: 'error';
      error: string;
    };

export type WorkerProcessKind = 'prompt' | 'exec' | 'shell' | string;

export interface WorkerProcess {
  kind: WorkerProcessKind;
  id: string;
  started_ms: number;
  pid: number | null;
  summary: string;
}

export interface WorkerProcessesResponse {
  processes: WorkerProcess[];
}

export interface WorkerKillProcessRequest {
  kind: WorkerProcessKind;
  id: string;
}

export interface WorkerKillProcessResponse {
  killed: boolean;
}

export interface WorkerLogLine {
  ts_ms: number;
  level: string;
  msg: string;
}

export interface WorkerLogsResponse {
  lines: WorkerLogLine[];
}

export type WorkerExecStreamKind = 'stdout' | 'stderr';

export type WorkerPromptInnerEvent =
  | { kind: 'agent'; text: string }
  | { kind: 'thought'; text: string }
  | { kind: 'tool_call'; id: string; title: string; status: string }
  | {
      kind: 'tool_update';
      id: string;
      title?: string | null;
      status?: string | null;
      output?: string | null;
    }
  | { kind: 'tool'; name: string; summary: string; is_error?: boolean }
  | { kind: 'status'; text: string }
  | { kind: 'error'; text?: string; message?: string; error?: string }
  | { kind: 'blocked'; title: string }
  | {
      kind: 'permission_request';
      approval_id: string;
      title: string;
      tool_kind?: string | null;
      summary: string;
      timeout_secs: number;
      expires_ms: number;
    }
  | {
      kind: 'permission_resolved';
      approval_id: string;
      decision: 'allow' | 'deny' | string;
      by: string | null;
      reason: string | null;
    }
  | { kind: string; [key: string]: unknown };

export type WorkerStreamPayload =
  | {
      kind: 'task_start';
      task_id: string;
      text: string;
      actor?: string;
      backend?: string | null;
      model?: string | null;
      reasoning?: string | null;
    }
  | {
      kind: 'prompt';
      task_id: string;
      event: WorkerPromptInnerEvent;
    }
  | {
      kind: 'task_done';
      task_id: string;
      stop_reason?: string | null;
      error?: string | null;
      duration_ms?: number;
      dropped_events?: number;
    }
  | {
      kind: 'exec_start';
      exec_id: string;
      command: string;
      cwd?: string | null;
      actor?: string;
    }
  | {
      kind: 'exec_out';
      exec_id: string;
      stream: WorkerExecStreamKind;
      b64: string;
    }
  | {
      kind: 'gap';
      exec_id?: string | null;
      dropped: number;
    }
  | {
      kind: 'exec_exit';
      exec_id: string;
      status: string;
      exit_code?: number | null;
      duration_ms?: number;
      dropped_bytes?: number;
      streamed?: boolean;
      error?: string | null;
    };

export interface WorkerStreamEnvelope {
  epoch: number;
  seq: number;
  ts_ms: number;
  payload: WorkerStreamPayload;
}

export interface WorkerPromptRequest {
  text: string;
  backend?: string;
  model?: string;
  reasoning?: string;
}

export interface WorkerPromptResponse {
  task_id: string;
}

export interface WorkerExecRequest {
  command: string;
  cwd?: string;
  timeout_ms?: number;
}

export interface WorkerExecResponse {
  exec_id: string;
}

export type WorkerCancelRequest = { task_id: string } | { exec_id: string };

export interface WorkerCancelResponse {
  cancelled: boolean;
}

export interface ExecOutputSegment {
  stream: WorkerExecStreamKind | 'gap';
  text: string;
  bytes: number;
}

export interface ConsoleExecEntry {
  kind: 'exec';
  uid: string;
  execId: string;
  command: string;
  cwd: string | null;
  actor: string;
  tsMs: number;
  status: string;
  running: boolean;
  exitCode: number | null;
  durationMs: number | null;
  droppedBytes: number;
  streamed: boolean;
  error: string | null;
  segments: ExecOutputSegment[];
  retainedBytes: number;
  truncated: boolean;
}

export interface ConsolePromptEntry {
  kind: 'prompt';
  uid: string;
  taskId: string;
  promptText: string;
  actor: string;
  backend: string | null;
  model: string | null;
  reasoning: string | null;
  tsMs: number;
  running: boolean;
  stopReason: string | null;
  error: string | null;
  durationMs: number | null;
  droppedEvents: number;
  userMessage: ChatMessage;
  assistantMessage: ChatMessage;
}

export interface ConsoleGapEntry {
  kind: 'gap';
  uid: string;
  tsMs: number;
  dropped: number;
}

export type ConsoleEntry = ConsoleExecEntry | ConsolePromptEntry | ConsoleGapEntry;

export type TaskKind = 'prompt' | 'exec' | 'tool';

export type TaskStatus =
  | 'running'
  | 'ok'
  | 'failed'
  | 'partial'
  | 'cancelled'
  | 'timeout'
  | 'error'
  | 'aborted';

export interface TaskActor {
  channel: 'ctl' | 'admin' | string;
  token_id?: string;
  token_name?: string;
  peer?: string;
}

export interface TaskWorkerResult {
  worker: string;
  status: string;
  exit_code: number | null;
  duration_ms: number | null;
  summary: string;
}

export interface TaskRecord {
  id: string;
  kind: TaskKind;
  actor: TaskActor;
  selector: string;
  workers: string[];
  text: string;
  params: Record<string, unknown>;
  status: TaskStatus;
  exit_code: number | null;
  stop_reason: string | null;
  error: string | null;
  started_ms: number;
  finished_ms: number | null;
  duration_ms: number | null;
  summary: string;
  results: TaskWorkerResult[];
  output_bytes: number;
  output_truncated: boolean;
  rerun_of?: string;
}

export interface TasksQueryParams {
  kind?: TaskKind | '';
  status?: TaskStatus | '';
  worker?: string;
  q?: string;
  before?: number;
  limit?: number;
}

export interface TasksResponse {
  tasks: TaskRecord[];
}

export interface TaskDetailResponse {
  task: TaskRecord;
}

export interface TaskRerunResponse {
  kind: TaskKind | string;
  task_id?: string;
  exec_id?: string;
}

export type BulkRowStatus =
  | 'queued'
  | 'running'
  | 'ok'
  | 'failed'
  | 'timeout'
  | 'cancelled'
  | 'denied'
  | 'busy'
  | 'offline'
  | string;

export interface BulkCounts {
  ok: number;
  failed: number;
  timeout: number;
  cancelled: number;
  denied: number;
  busy: number;
  offline: number;
}

export interface BulkExecRequest {
  selector: string;
  command: string;
  cwd?: string;
  timeout_ms?: number;
  max_parallel?: number;
}

export interface BulkExecResponse {
  bulk_id: string;
  workers: string[];
}

export interface BulkSummary {
  bulk_id: string;
  command: string;
  selector: string;
  started_ms: number;
  done: boolean;
  counts: BulkCounts;
}

export interface BulkListResponse {
  bulks: BulkSummary[];
}

export interface BulkRowSnapshot {
  worker: string;
  exec_id: string | null;
  status: BulkRowStatus;
  exit_code: number | null;
  duration_ms: number | null;
  bytes: number;
  dropped_bytes: number;
}

export interface BulkGroup {
  key: string;
  exit_code: number | null;
  status: BulkRowStatus;
  workers: string[];
  sample: string;
  bytes: number;
}

export interface BulkSnapshotResponse {
  bulk_id: string;
  command: string;
  cwd?: string | null;
  selector: string;
  max_parallel: number;
  started_ms: number;
  done: boolean;
  rows: BulkRowSnapshot[];
  counts: BulkCounts;
  groups?: BulkGroup[];
  duration_ms?: number | null;
}

export interface BulkCancelResponse {
  cancelled: boolean;
}

export type BulkStreamPayload =
  | {
      kind: 'bulk_start';
      bulk_id: string;
      command: string;
      cwd?: string | null;
      selector: string;
      workers: string[];
      max_parallel: number;
      actor?: string;
    }
  | {
      kind: 'row';
      worker: string;
      exec_id?: string | null;
      status: BulkRowStatus;
    }
  | {
      kind: 'out';
      worker: string;
      exec_id?: string | null;
      stream: WorkerExecStreamKind;
      b64: string;
    }
  | {
      kind: 'gap';
      worker: string;
      exec_id?: string | null;
      dropped: number;
    }
  | {
      kind: 'exit';
      worker: string;
      exec_id?: string | null;
      status: BulkRowStatus;
      exit_code: number | null;
      duration_ms: number | null;
      dropped_bytes?: number;
    }
  | {
      kind: 'bulk_done';
      bulk_id: string;
      counts: BulkCounts;
      groups: BulkGroup[];
      duration_ms: number;
    };

export interface BulkStreamEnvelope {
  seq: number;
  ts_ms: number;
  payload: BulkStreamPayload;
}

export interface RunbookParam {
  name: string;
  label?: string | null;
  default?: string | null;
  required: boolean;
  choices?: string[] | null;
}

export interface Runbook {
  id: string;
  name: string;
  description: string;
  command: string;
  params: RunbookParam[];
  selector: string;
  allow_selector_override: boolean;
  timeout_ms: number | null;
  max_parallel: number | null;
  created_by: string;
  created_ms: number;
  updated_ms: number;
  last_run_ms: number | null;
  last_bulk_id: string | null;
}

export interface RunbookPayload {
  name: string;
  description: string;
  command: string;
  params: RunbookParam[];
  selector: string;
  allow_selector_override: boolean;
  timeout_ms?: number | null;
  max_parallel?: number | null;
}

export interface RunbooksResponse {
  runbooks: Runbook[];
}

export interface RunbookResponse {
  runbook: Runbook;
}

export interface RunbookDeleteResponse {
  deleted: boolean;
}

export interface RunbookRunRequest {
  params: Record<string, string>;
  selector?: string;
}

export interface RunbookRunResponse {
  bulk_id: string;
  workers: string[];
  command: string;
}

export interface ShellRecordingRecord {
  id: string;
  shell_id: string;
  worker: string;
  actor: string;
  started_ms: number;
  duration_ms: number;
  bytes: number;
  width: number;
  height: number;
  file: string;
  truncated: boolean;
  input_recorded: boolean;
  dropped_events?: number;
}

export interface RecordingsQueryParams {
  worker?: string;
  limit?: number;
}

export interface RecordingsResponse {
  recordings: ShellRecordingRecord[];
}

export interface FleetApprovalOwner {
  kind: 'ctl' | 'admin' | string;
  id: number;
}

export interface FleetApproval {
  approval_id: string;
  task_id: string;
  worker_id: string;
  owner: FleetApprovalOwner;
  title: string;
  kind: string | null;
  summary: string;
  created_ms: number;
  expires_ms: number;
}

export interface ApprovalsResponse {
  approvals: FleetApproval[];
}

export interface ApprovalResolveResponse {
  resolved: boolean;
}

export interface WorkerSessionSummary {
  session_id: string;
  backend: string;
  agent_name: string;
  model: string | null;
  updated_at_secs: number;
  turn_count: number;
  preview: string;
  active_task_id: string | null;
}

export interface WorkerSessionsResponse {
  sessions: WorkerSessionSummary[];
}

export type WorkerSessionEntry =
  | {
      kind: 'meta';
      backend: string;
      agent_name: string;
      model: string | null;
      created_at_secs: number;
    }
  | {
      kind: 'turn';
      role: string;
      text: string;
      ts_secs: number;
    }
  | {
      kind: 'tool';
      name: string;
      summary: string;
      is_error: boolean;
      ts_secs: number;
    }
  | {
      kind: 'subagent';
      session_id: string;
      backend: string;
      model: string | null;
      task_summary: string;
      status: string;
      ts_secs: number;
    };

export interface WorkerSessionHistoryResponse {
  session_id: string;
  entries: WorkerSessionEntry[];
  truncated: boolean;
  total_entries: number;
}

export interface WorkerSessionResumeRequest {
  text: string;
  backend?: string;
  model?: string;
  reasoning?: string;
  timeout_secs?: number;
  show_thoughts?: boolean;
}

export interface WorkerSessionResumeResponse {
  task_id: string;
}

export interface WorkerSessionTerminateResponse {
  cancelled: boolean;
  task_id: string | null;
}

export type WorkerFileKind = 'file' | 'dir' | 'symlink' | 'other';

export interface WorkerFileEntry {
  name: string;
  kind: WorkerFileKind | string;
  size: number;
  mtime_secs: number;
}

export interface WorkerFilesResponse {
  path: string;
  entries: WorkerFileEntry[];
  truncated: boolean;
}

export interface WorkerFileDownloadResult {
  blob: Blob;
  sha256: string | null;
  size: number;
  filename: string;
}

export interface WorkerFileUploadChunkRequest {
  upload_id: string;
  path: string;
  offset: number;
  b64: string;
  final_chunk: boolean;
  sha256?: string;
  total_size?: number;
  overwrite?: boolean;
}

export interface WorkerFileUploadResponse {
  ok?: boolean;
  path?: string;
  size?: number;
  sha256?: string;
}

// ---------------------------------------------------------------- RMM Detailed Inventory

export interface DiskInfo {
  name: string;
  size_bytes: number;
  model: string;
}

export interface NicInfo {
  name: string;
  mac: string;
}

export interface HardwareInfo {
  cpu: string;
  cores: number;
  ram_bytes: number;
  disks: DiskInfo[];
  nics: NicInfo[];
  serial: string;
  model: string;
}

export interface OsInfo {
  name: string;
  version: string;
  kernel: string;
  uptime_secs: number;
}

export interface SoftwareItem {
  name: string;
  version: string;
  source: string;
}

export interface InventoryUserInfo {
  logged_in: string[];
  admins: string[];
}

export interface DetailedInventory {
  hw: HardwareInfo;
  os: OsInfo;
  software: SoftwareItem[];
  users: InventoryUserInfo;
  collected_at_unix: number;
  sha256: string;
}

export interface InventoryEntry {
  worker_id: string;
  inventory: DetailedInventory;
}

export type InventoryViewMode = 'host' | 'software';

export interface InventoryQueryParams {
  selector?: string;
  view?: InventoryViewMode;
}

export interface InventoryResponse {
  inventory: InventoryEntry[];
}

export interface WorkerInventoryRefreshResponse {
  changed: boolean;
  inventory: DetailedInventory | null;
}

// ---------------------------------------------------------------- Usage Aggregates

export interface UsageCounters {
  rpc_count: number;
  exec_secs: number;
  bytes_in: number;
  bytes_out: number;
  prompt_tokens_in: number;
  prompt_tokens_out: number;
  cache_read_tokens: number;
}

export type UsageGroupBy = 'worker' | 'token';

export interface UsageRow {
  id: string;
  total: UsageCounters;
  buckets: [number, UsageCounters][];
}

export interface UsageRateLimit {
  rpm: number;
  burst: number;
}

export interface UsageQueryParams {
  group_by?: UsageGroupBy;
  from?: number;
  to?: number;
}

export interface UsageResponse {
  usage: UsageRow[];
  total: UsageCounters;
  timeline: [number, UsageCounters][];
  group_by: UsageGroupBy;
  from: number;
  to: number;
  row_count: number;
  rate_limit: UsageRateLimit;
}

// ---------------------------------------------------------------- Telegram Bot Bridge

export type TelegramChatRole = 'admin' | 'notify';
export type TelegramMode = 'poll' | 'webhook' | string;
export type TelegramTokenSource = 'none' | 'env' | 'cli_file' | 'config_file' | 'direct' | string;

export interface TelegramUserRule {
  id: number;
  name: string;
}

export interface TelegramChatRule {
  id: number;
  thread_id?: number | null;
  role: TelegramChatRole;
  users: number[];
  events: string[];
  approvals: boolean;
}

export interface TelegramMetricsSnapshot {
  updates_received: number;
  updates_denied: number;
  messages_sent: number;
  alerts_emitted: number;
  alerts_coalesced: number;
  conflicts_409: number;
  rate_limits_429: number;
  poll_errors: number;
  webhook_accepted: number;
  webhook_denied: number;
  active_sessions: number;
  pending_interactions: number;
}

export interface TelegramStatusResponse {
  enabled: boolean;
  mode: TelegramMode;
  token_configured: boolean;
  source: TelegramTokenSource;
  bot_username: string | null;
  users: TelegramUserRule[];
  chats: TelegramChatRule[];
  max_sessions: number;
  approval_ttl_secs: number;
  metrics: TelegramMetricsSnapshot;
}

export interface TelegramUpdatePayload {
  enabled?: boolean;
  users?: TelegramUserRule[];
  chats?: TelegramChatRule[];
  max_sessions?: number;
  approval_ttl_secs?: number;
}

export interface TelegramTestRequest {
  chat_id?: number | null;
}

export interface TelegramTestResponse {
  ok: boolean;
  sent_to: number[];
}

// ---------------------------------------------------------------- TOTP 2FA

export interface TotpStatusResponse {
  enrolled: boolean;
  created_at: number | null;
  recovery_remaining: number;
}

export interface TotpEnrollResponse {
  secret_b32: string;
  otpauth_uri: string;
}

export interface TotpConfirmResponse {
  enrolled: boolean;
  recovery_codes: string[];
}

export interface TotpDisableRequest {
  code?: string;
  recovery_code?: string;
}

export interface TotpDisableResponse {
  enrolled: boolean;
  ok: boolean;
}

// ---------------------------------------------------------------- Fleet SSE Alerts

export type KnownAlertEvent =
  | 'worker.offline'
  | 'task.failed'
  | 'disk.high'
  | 'token.expiring'
  | 'task.interrupted'
  | 'approval.requested'
  | 'enrollment.pending';

export interface FleetAlertEvent {
  kind: KnownAlertEvent | string;
  title: string;
  body: string;
  tag: string;
  worker_id?: string;
  ts_ms: number;
}

// ---------------------------------------------------------------- Main Agent

export interface MainAsk {
  ask_id: string;
  question: string;
  options: string[];
  expires_at: number;
}

/** `handoff_id` is set for workflow asks, which also accept free text. */
export interface MainPendingAsk {
  handoff_id?: string;
  ask: MainAsk;
}

export type InboxKind = 'queued' | 'steer';

export interface InboxMessage {
  id: number;
  from: string;
  kind: InboxKind;
  text: string;
  ts: number;
  untrusted_data?: boolean;
}

export interface MainStatusResponse {
  busy: boolean;
  backend: string;
  model: string | null;
  pending_approvals: PendingApproval[];
  asks: MainPendingAsk[];
  queued?: number;
  queued_items?: InboxMessage[];
}

export interface MainPromptResponse {
  accepted: boolean;
  queued?: boolean;
  id?: number;
  position?: number;
  mode?: InboxKind;
}

export interface MainQueueResponse {
  queued: number;
  items: InboxMessage[];
}

/** One frame of the redacted `/api/main/stream`. */
export interface MainEvent {
  id: number;
  ts_ms: number;
  kind: string;
  payload: AgentEventPayload;
}

export type MainHistoryEntry =
  | { kind: 'meta' }
  | { kind: 'turn'; role: string; text: string; model: string | null; ts_secs: number }
  | { kind: 'tool'; name: string; summary: string; is_error: boolean; ts_secs: number }
  | { kind: 'subagent'; backend: string; task_summary: string; status: string; ts_secs: number };

export interface MainHistoryResponse {
  entries: MainHistoryEntry[];
}

export interface MainMemoryEntry {
  name: string;
  body: string;
}

export interface MainMemoryResponse {
  memory: MainMemoryEntry[];
}

export type MainHandoffState = 'running' | 'awaiting_human' | 'done' | 'failed' | 'cancelled';

export interface MainHandoff {
  id: string;
  workflow: string;
  project_id: string | null;
  title: string;
  panel: string | null;
  state: MainHandoffState;
  created_at: number;
  updated_at: number;
}

export interface MainHandoffsResponse {
  handoffs: MainHandoff[];
}

export interface MainDesign {
  id: string;
  files: string[];
}

export interface MainDesignsResponse {
  designs: MainDesign[];
}

export interface MainAnswerAskRequest {
  choice?: number;
  text?: string;
}

// ---------------------------------------------------------------- Projects

export interface ProjectManagerSpec {
  backend: string | null;
  model: string | null;
  reasoning: string | null;
  role: string | null;
  max_subagents: number | null;
}

export type ProjectPermissionMode = 'ask' | 'auto-read' | 'auto-all' | 'plan';

export interface ProjectPermission {
  mode: ProjectPermissionMode;
  /** Unix seconds after which `auto-all` falls back to `ask`. */
  unattended_until: number | null;
}

export type EscapeMode = 'deny' | 'ask' | 'preapproved';

export type NetPolicy = 'off' | 'ask' | 'on';
export type PodmanPolicy = 'off' | 'ask' | 'on';

export interface PreapprovedGrant {
  path: string;
  access: 'read' | 'write';
  ttl_secs: number;
}

export interface EscapePolicy {
  mode: EscapeMode;
  grants: PreapprovedGrant[];
  net_policy?: NetPolicy;
  podman_policy?: PodmanPolicy;
}

export type ProjectStatus = 'active' | 'paused' | 'archived';

export interface ProjectSpec {
  id: string;
  name: string;
  worker_id: string;
  subdir: string;
  manager: ProjectManagerSpec;
  permission: ProjectPermission;
  escape: EscapePolicy;
  workflow_default: string | null;
  status: ProjectStatus;
}

export interface Project extends ProjectSpec {
  manager_session_id: string | null;
  created_by: string;
  created_at: number;
}

export interface ProjectsResponse {
  projects: Project[];
}

export interface ProjectNetPolicyResponse {
  project: Project;
  previous: NetPolicy;
}

export interface ProjectPodmanPolicyResponse {
  project: Project;
  previous: PodmanPolicy;
}

export interface ProjectDeleteResponse {
  deleted: boolean;
}

// ---------------------------------------------------------------- Provisioning

export type ProvisionKind =
  | { kind: 'worker'; profile: 'restricted' | 'full'; tags: string[] }
  | { kind: 'worker_batch'; profile: 'restricted' | 'full'; tags: string[]; max_uses: number }
  | { kind: 'reactivate'; worker_id: string };

export type ProvisionStatus =
  | { state: 'pending_human' | 'approved' | 'claimed' | 'denied' | 'expired' | 'cancelled' }
  | { state: 'bound'; worker_id: string };

export interface ProvisionRequest {
  id: string;
  kind: ProvisionKind;
  name: string;
  ttl_secs: number;
  origin: { frontend: string; principal_id: string; level: AdminLevel };
  /** Untrusted free text; render quoted. */
  note: string;
  params_hash: string;
  status: ProvisionStatus;
  created_at: number;
  expires_at: number;
  token_id: string | null;
  token_expires_at: number | null;
  bound_workers: string[];
}

export interface ProvisionListResponse {
  requests: ProvisionRequest[];
}

/** One-time claim result. Holds a secret: never store, log or stream it. */
export interface ClaimedProvision {
  id: string;
  secret: string;
  command: string;
  token_id: string;
  expires_at: number | null;
  max_uses: number | null;
}

// ---------------------------------------------------------------- Accounts & Quotas

export interface UsageWindow {
  turns: number;
  input_tokens: number;
  output_tokens: number;
  cost_usd: number;
}

export interface QuotaBucket {
  label: string;
  remaining_pct?: number | null;
  resets_at?: string | null;
  disabled?: boolean;
  /** Free text (e.g. DeepSeek balance line). Render as plain text. */
  detail?: string | null;
}

export interface AccountUsage {
  name: string;
  backend: string;
  enabled: boolean;
  priority?: number;
  tags: string[];
  last_5h?: UsageWindow;
  last_day?: UsageWindow;
  last_week?: UsageWindow;
  /** Unix seconds; `null`/absent when the account is not cooling down. */
  cooldown_until?: number | null;
  quotas?: QuotaBucket[];
  provider_label?: string | null;
}

export type AccountStrategy =
  | 'failover'
  | 'least_loaded'
  | 'round_robin'
  | 'highest_quota'
  | 'cache_robin';

export interface AccountsResponse {
  accounts: AccountUsage[] | null;
  account_strategy?: AccountStrategy;
  account_strategies?: AccountStrategy[];
}

export interface AccountStrategyResponse {
  account_strategy: AccountStrategy;
}

export type CandidateTier = 'primary' | 'reserve' | 'default' | 'low' | 'unavailable' | 'missing';

export interface RankedRoleCandidate {
  rank: number;
  pool_index: number;
  candidate: string;
  backend: string;
  model: string;
  reasoning?: string | null;
  account?: string | null;
  tier: CandidateTier;
  priority?: number | null;
  quota_bucket: string;
  score: number;
  best_account?: string | null;
  status: string;
  selected: boolean;
}

export interface RoleCandidatesResponse {
  roles: string[];
  candidates: Record<string, string[]>;
  ranked?: Record<string, RankedRoleCandidate[]>;
  source: string;
  source_label: string;
  warning: string | null;
  suggest_migration: boolean;
}

// ---------------------------------------------------------------- Pairing

/** HTTP view of a pending worker pairing. Only the masked `pair_code_hint` is exposed. */
export interface PairingPublicView {
  id: string;
  pair_code_hint: string;
  fingerprint: string;
  worker_name: string | null;
  hostname: string;
  os: string;
  arch: string;
  peer: string;
  tags: string[];
  created_at: number;
  expires_at: number;
}

export interface PairingsResponse {
  pairings: PairingPublicView[];
}

export interface PairingApproveRequest {
  /** The full code is read from the worker's screen and typed by the approving human. */
  pair_code: string;
  expected_fingerprint?: string;
  approved_tags?: string[];
}

// ---------------------------------------------------------------- Main Agent Config & Schedules

export interface MainConfig {
  approval_mode: string;
  backend: string;
  model: string;
  compact_stale_ttl_secs: {
    stored: number | null;
    effective: number;
  };
  subagent_default_backend: string | null;
}

export interface MainModeRequest {
  mode: string;
  /** Required (`"auto-all"` or `"full-auto"`) when `mode` is `auto-all` or `full-auto`. */
  confirm?: string;
}

export interface MainConfigPatch {
  /** `"default"` resets to the built-in value; `null` clears the stored override. */
  compact_stale_ttl_secs?: number | 'default' | null;
  subagent_default_backend?: string | null;
}

export interface MainSchedule {
  id: string;
  label: string;
  /** Untrusted free text; render as plain text, never as markdown. */
  prompt: string;
  next_fire_unix: number;
  interval_secs: number | null;
  reply_chat_id: number | null;
  created_by: string;
  level: AdminLevel;
  created_at: number;
}

export interface MainSchedulesResponse {
  schedules: MainSchedule[];
}

// ---------------------------------------------------------------- Server Settings

export type ServerSettingsValue = string | number | boolean | null | Record<string, unknown>;

export interface ServerSettings {
  profile: string | null;
  require_worker_approval: boolean;
  disable_legacy_worker_token: boolean;
  admin_agent_autoapprove: boolean;
  max_acp: number;
  /** `0` disables step-up re-authentication. */
  step_up_ttl_secs: number;
  shell_recording: ShellRecordingPolicy;
  audit_retention_days: number;
  default_token_ttl_secs: number;
  telegram?: Record<string, unknown>;
}

export interface ServerSettingsView {
  settings: ServerSettings;
  restart_required: string[];
  pending: Record<string, ServerSettingsValue>;
  fields: Record<string, { restart_required: boolean }>;
  persisted: boolean;
}

/** Partial update for `PATCH /api/settings`. Lowering security needs step-up. */
export type ServerSettingsPatch = Partial<Omit<ServerSettings, 'telegram'>>;

// ---------------------------------------------------------------- Skills

export interface SkillEntry {
  name: string;
  description: string;
  sha256: string;
  /** Complete `SKILL.md` text. Render as plain text (`<pre>`). */
  content: string;
}

export interface SkillsResponse {
  skills: SkillEntry[];
}

export interface SkillPutRequest {
  content: string;
}

export interface SkillDeleteResponse {
  deleted: boolean;
}
