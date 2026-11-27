import type { AgentEventPayload, MessagePart, WorkerPromptInnerEvent } from '@/types/api';

export interface PartReduceResult {
  handled: boolean;
  activity?: string;
}

/**
 * Apply a streamed agent event (`agent`, `thought`, `tool_call`, `tool_update`,
 * `tool`, `blocked`, `status`, `error`) to an array of `MessagePart`s.
 */
export function applyMessagePartEvent(
  parts: MessagePart[],
  payload: AgentEventPayload | WorkerPromptInnerEvent,
  currentActivity = ''
): PartReduceResult {
  switch (payload.kind) {
    case 'agent': {
      const text = typeof payload.text === 'string' ? payload.text : '';
      if (!text) return { handled: true };
      const lastPart = parts[parts.length - 1];
      if (lastPart && lastPart.kind === 'text') {
        lastPart.text += text;
      } else {
        parts.push({ kind: 'text', text });
      }
      const nextActivity =
        !currentActivity || currentActivity.startsWith('Starting ') || currentActivity === 'Thinking...'
          ? 'Writing response...'
          : undefined;
      return { handled: true, activity: nextActivity };
    }

    case 'thought': {
      const text = typeof payload.text === 'string' ? payload.text : '';
      if (!text) return { handled: true };
      const lastPart = parts[parts.length - 1];
      if (lastPart && lastPart.kind === 'thought') {
        lastPart.text += text;
      } else {
        parts.push({ kind: 'thought', text });
      }
      return { handled: true, activity: 'Thinking...' };
    }

    case 'tool_call':
    case 'tool_update': {
      const id = typeof payload.id === 'string' ? payload.id : '';
      if (!id) return { handled: true };
      const title = typeof payload.title === 'string' && payload.title ? payload.title : undefined;
      const status = typeof payload.status === 'string' && payload.status ? payload.status : undefined;
      const output =
        'output' in payload && typeof payload.output === 'string' ? payload.output : undefined;

      const existing = parts.find(
        (p): p is Extract<MessagePart, { kind: 'tool_call' }> => p.kind === 'tool_call' && p.id === id
      );
      if (existing) {
        if (title) existing.title = title;
        if (status) existing.status = status;
        if (output !== undefined) existing.output = output;
      } else {
        parts.push({
          kind: 'tool_call',
          id,
          title: title ?? 'Tool call',
          status: status ?? 'running',
          output: output ?? null,
        });
      }

      const effectiveTitle = existing?.title ?? title ?? 'tool';
      const effectiveStatus = (status ?? existing?.status ?? '').toLowerCase();
      const nextActivity =
        effectiveStatus === 'pending' ||
        effectiveStatus === 'in_progress' ||
        effectiveStatus === 'running'
          ? `Running ${effectiveTitle}...`
          : undefined;
      return { handled: true, activity: nextActivity };
    }

    case 'tool': {
      parts.push({
        kind: 'tool',
        name: typeof payload.name === 'string' ? payload.name : 'tool',
        summary: typeof payload.summary === 'string' ? payload.summary : '',
        is_error: Boolean(payload.is_error),
      });
      return { handled: true };
    }

    case 'blocked': {
      parts.push({
        kind: 'blocked',
        title: typeof payload.title === 'string' ? payload.title : 'Blocked tool',
      });
      return { handled: true };
    }

    case 'permission_request': {
      const reqId = typeof payload.approval_id === 'string' ? payload.approval_id : '';
      if (!reqId) return { handled: true };
      const tool =
        typeof payload.title === 'string' && payload.title ? payload.title : 'Permission request';
      const summary = typeof payload.summary === 'string' ? payload.summary : '';
      const toolKind = typeof payload.tool_kind === 'string' ? payload.tool_kind : null;
      const expiresInSecs =
        typeof payload.timeout_secs === 'number' && Number.isFinite(payload.timeout_secs)
          ? payload.timeout_secs
          : undefined;
      const args = {
        tool_kind: toolKind,
        expires_in_secs: expiresInSecs,
      };

      const existing = parts.find(
        (p): p is Extract<MessagePart, { kind: 'approval_request' }> =>
          p.kind === 'approval_request' && p.req_id === reqId
      );
      if (existing) {
        existing.tool = tool;
        existing.summary = summary;
        existing.args = args;
        existing.required_level = 'operator';
        if (!existing.resolved) {
          existing.resolved = false;
        }
      } else {
        parts.push({
          kind: 'approval_request',
          req_id: reqId,
          tool,
          summary,
          args,
          required_level: 'operator',
          resolved: false,
        });
      }
      return { handled: true, activity: 'Awaiting approval…' };
    }

    case 'permission_resolved': {
      const reqId = typeof payload.approval_id === 'string' ? payload.approval_id : '';
      if (!reqId) return { handled: true };
      const allowed = payload.decision === 'allow';
      const by = typeof payload.by === 'string' && payload.by ? payload.by : null;
      const reason = typeof payload.reason === 'string' && payload.reason ? payload.reason : null;
      const verb = allowed ? 'approved' : 'denied';
      let note: string | undefined;
      if (by && reason) {
        note = `${verb} by ${by} (${reason})`;
      } else if (by) {
        note = `${verb} by ${by}`;
      } else if (reason) {
        note = `${verb} (${reason})`;
      }

      const existing = parts.find(
        (p): p is Extract<MessagePart, { kind: 'approval_request' }> =>
          p.kind === 'approval_request' && p.req_id === reqId
      );
      if (existing) {
        existing.resolved = true;
        existing.allowed = allowed;
        if (note) {
          existing.note = note;
        }
      }
      return { handled: true };
    }

    case 'status': {
      const text = typeof payload.text === 'string' ? payload.text : '';
      if (!text) return { handled: true };
      parts.push({ kind: 'status', text });
      return { handled: true };
    }

    case 'error': {
      const text =
        (typeof payload.text === 'string' && payload.text) ||
        (typeof payload.message === 'string' && payload.message) ||
        (typeof payload.error === 'string' && payload.error) ||
        'Agent error';
      parts.push({ kind: 'error', text });
      return { handled: true };
    }

    default:
      return { handled: false };
  }
}
