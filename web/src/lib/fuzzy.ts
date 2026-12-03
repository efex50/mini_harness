/**
 * Subsequence fuzzy score: `null` when `query` does not match `text`, otherwise higher is
 * better (consecutive and word-start matches count extra).
 */
export function fuzzyScore(query: string, text: string): number | null {
  const q = query.toLowerCase().replace(/\s+/g, '');
  const t = text.toLowerCase();
  let score = 0;
  let from = 0;
  let previous = -2;
  for (const ch of q) {
    const at = t.indexOf(ch, from);
    if (at === -1) return null;
    score += 1;
    if (at === previous + 1) score += 3;
    if (at === 0 || ' -_:./'.includes(t[at - 1] ?? '')) score += 2;
    previous = at;
    from = at + 1;
  }
  return score - t.length / 1000;
}
