import type { WorkerInventoryView } from '@/types/api';

/** Parses a comma-separated worker selector into trimmed non-empty tokens. */
export function parseSelectorTokens(selector: string): string[] {
  return selector
    .split(',')
    .map((part) => part.trim())
    .filter((part) => part.length > 0);
}

/** Collects sorted unique effective tags across known workers. */
export function collectKnownTags(workers: WorkerInventoryView[]): string[] {
  const tags = new Set<string>();
  for (const worker of workers) {
    for (const tag of worker.tags) {
      if (tag) tags.add(tag);
    }
  }
  return Array.from(tags).sort((a, b) => a.localeCompare(b));
}

/**
 * Computes which online workers match a selector using the backend's
 * comma-separated union syntax (`all`, `tag:<t>`, or exact worker id).
 */
export function matchOnlineWorkers(
  workers: WorkerInventoryView[],
  selector: string
): WorkerInventoryView[] {
  const tokens = parseSelectorTokens(selector);
  if (tokens.length === 0) return [];
  const hasAll = tokens.includes('all');
  const tagSet = new Set<string>();
  const idSet = new Set<string>();

  for (const token of tokens) {
    if (token.startsWith('tag:')) {
      const tag = token.slice(4);
      if (tag) tagSet.add(tag);
    } else if (token !== 'all') {
      idSet.add(token);
    }
  }

  return workers.filter((worker) => {
    if (!worker.online) return false;
    if (hasAll) return true;
    if (idSet.has(worker.id)) return true;
    for (const tag of worker.tags) {
      if (tagSet.has(tag)) return true;
    }
    return false;
  });
}

/** Toggles a selector token inside a comma-separated selector expression. */
export function toggleSelectorToken(selector: string, token: string): string {
  const tokens = parseSelectorTokens(selector);
  if (token === 'all') {
    return tokens.length === 1 && tokens[0] === 'all' ? '' : 'all';
  }
  const withoutAll = tokens.filter((item) => item !== 'all');
  const idx = withoutAll.indexOf(token);
  if (idx >= 0) {
    withoutAll.splice(idx, 1);
  } else {
    withoutAll.push(token);
  }
  return withoutAll.join(', ');
}
