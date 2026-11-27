import type { RunbookParam } from '@/types/api';

export const PARAM_NAME_RE = /^[a-z_][a-z0-9_]{0,31}$/;

export interface CommandSegment {
  text: string;
  isPlaceholder: boolean;
  name: string;
  validName: boolean;
}

const PLACEHOLDER_TOKEN_RE = /(\{\{[^{}\n]*\}\})/g;

/** Splits a command string into literal text and `{{...}}` placeholder segments. */
export function splitCommandSegments(command: string): CommandSegment[] {
  if (!command) return [];
  const parts = command.split(PLACEHOLDER_TOKEN_RE);
  const segments: CommandSegment[] = [];
  for (const part of parts) {
    if (!part) continue;
    if (part.startsWith('{{') && part.endsWith('}}') && part.length >= 4) {
      const inner = part.slice(2, -2);
      segments.push({
        text: part,
        isPlaceholder: true,
        name: inner,
        validName: PARAM_NAME_RE.test(inner),
      });
    } else {
      segments.push({
        text: part,
        isPlaceholder: false,
        name: '',
        validName: false,
      });
    }
  }
  return segments;
}

export interface DetectedPlaceholder {
  name: string;
  valid: boolean;
}

/** Extracts unique `{{...}}` placeholders in order of first appearance. */
export function detectPlaceholders(command: string): DetectedPlaceholder[] {
  const seen = new Set<string>();
  const result: DetectedPlaceholder[] = [];
  for (const seg of splitCommandSegments(command)) {
    if (!seg.isPlaceholder) continue;
    if (seen.has(seg.name)) continue;
    seen.add(seg.name);
    result.push({
      name: seg.name,
      valid: seg.validName,
    });
  }
  return result;
}

/** POSIX shell single-quoting matching server behavior (`'...'` with `'` -> `'\''`). */
export function shellQuote(value: string): string {
  return "'" + value.replace(/'/g, "'\\''") + "'";
}

/** Renders a preview of a runbook command with parameter values shell-quoted. */
export function renderCommandPreview(
  command: string,
  values: Record<string, string>,
  params: RunbookParam[]
): string {
  const paramMap = new Map<string, RunbookParam>();
  for (const p of params) {
    paramMap.set(p.name, p);
  }
  return splitCommandSegments(command)
    .map((seg) => {
      if (!seg.isPlaceholder) return seg.text;
      if (!seg.validName) return seg.text;
      const param = paramMap.get(seg.name);
      const val = values[seg.name] ?? param?.default ?? '';
      return shellQuote(val);
    })
    .join('');
}

export interface EditorParamDraft {
  key: number;
  name: string;
  label: string;
  defaultValue: string;
  required: boolean;
  choicesRaw: string;
}

export function parseChoicesList(raw: string): string[] {
  return raw
    .split(',')
    .map((item) => item.trim())
    .filter((item) => item.length > 0);
}

export function validateRunbookEditor(fields: {
  name: string;
  command: string;
  selector: string;
  params: EditorParamDraft[];
  timeoutSecs: string;
  maxParallel: string;
}): string[] {
  const errors: string[] = [];

  if (!fields.name.trim()) {
    errors.push('Runbook name is required.');
  }
  if (!fields.command.trim()) {
    errors.push('Command template is required.');
  }
  if (!fields.selector.trim()) {
    errors.push('Default selector is required.');
  }

  const declaredNames = new Set<string>();
  fields.params.forEach((p, idx) => {
    const trimmed = p.name.trim();
    if (!trimmed) {
      errors.push(`Parameter #${idx + 1} is missing a name.`);
      return;
    }
    if (!PARAM_NAME_RE.test(trimmed)) {
      errors.push(
        `Parameter "${trimmed}" must match ^[a-z_][a-z0-9_]{0,31}$ (lowercase letters, digits, underscore; cannot start with a digit).`
      );
    } else if (declaredNames.has(trimmed)) {
      errors.push(`Duplicate parameter name "${trimmed}".`);
    } else {
      declaredNames.add(trimmed);
    }

    const choices = parseChoicesList(p.choicesRaw);
    if (choices.length > 0 && p.defaultValue !== '' && !choices.includes(p.defaultValue)) {
      errors.push(
        `Default value "${p.defaultValue}" for parameter "${trimmed}" must be one of its choices.`
      );
    }
  });

  for (const ph of detectPlaceholders(fields.command)) {
    if (!ph.valid) {
      errors.push(
        `Invalid placeholder "{{${ph.name}}}" in command; names must match ^[a-z_][a-z0-9_]{0,31}$.`
      );
    } else if (!declaredNames.has(ph.name)) {
      errors.push(`Placeholder "{{${ph.name}}}" in command is not declared in parameters.`);
    }
  }

  const timeoutRaw = fields.timeoutSecs.trim();
  if (timeoutRaw !== '') {
    const num = Number(timeoutRaw);
    if (!Number.isFinite(num) || num <= 0) {
      errors.push('Timeout (s) must be a positive number.');
    }
  }

  const maxParRaw = fields.maxParallel.trim();
  if (maxParRaw !== '') {
    const num = Number(maxParRaw);
    if (!Number.isInteger(num) || num < 1) {
      errors.push('Max parallel must be a whole number of at least 1.');
    }
  }

  return errors;
}
