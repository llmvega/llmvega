// The command palette: pages, records and actions found by typing a few letters.

export interface Command {
  id: string;
  label: string;
  /** Pages, records or actions; shown as headings in this order. */
  group: "Pages" | "Records" | "Actions";
  /** What it is, shown beside it: a section, or the kind of record. */
  detail?: string;
  /** Other words it is found by. */
  keywords?: string[];
  href?: string;
  run?: () => void;
}

/**
 * How well a query matches some text: higher is better, and `null` when it does not. Every letter
 * typed must appear in order; a match at the start, at the start of a word, or all together scores more.
 */
export function matchScore(text: string, query: string): number | null {
  const t = text.toLowerCase();
  const q = query.trim().toLowerCase();
  if (!q) return 0;
  if (t === q) return 1000;
  if (t.startsWith(q)) return 800 - t.length;
  const word = t.split(/[\s/·_-]+/).findIndex((w) => w.startsWith(q));
  if (word >= 0) return 600 - word * 10 - t.length;
  const at = t.indexOf(q);
  if (at >= 0) return 400 - at - t.length;
  // Letters in order, each after the last: `rl` finds "rate limits".
  let score = 200;
  let from = 0;
  for (const ch of q) {
    if (ch === " ") continue;
    const found = t.indexOf(ch, from);
    if (found < 0) return null;
    score -= found - from;
    from = found + 1;
  }
  return Math.max(score, 1) - t.length / 100;
}

const ORDER: Command["group"][] = ["Pages", "Records", "Actions"];

/** The commands a query finds, best first within each group, at most `limit` in all. */
export function rankCommands(commands: Command[], query: string, limit = 50): Command[] {
  const scored = commands
    .map((c, i) => {
      const scores = [c.label, ...(c.keywords ?? [])].map((t) => matchScore(t, query)).filter((s): s is number => s !== null);
      return { c, i, score: scores.length ? Math.max(...scores) : null };
    })
    .filter((x): x is { c: Command; i: number; score: number } => x.score !== null);
  scored.sort((a, b) => ORDER.indexOf(a.c.group) - ORDER.indexOf(b.c.group) || b.score - a.score || a.i - b.i);
  return scored.slice(0, limit).map((x) => x.c);
}

/** Whether a key press opens the palette: ⌘K, Ctrl+K, or `/` when not typing somewhere. */
export function opensPalette(e: Pick<KeyboardEvent, "key" | "metaKey" | "ctrlKey" | "altKey">, typing: boolean): boolean {
  if (e.key.toLowerCase() === "k" && (e.metaKey || e.ctrlKey) && !e.altKey) return true;
  return e.key === "/" && !typing && !e.metaKey && !e.ctrlKey && !e.altKey;
}

/** The next position when moving through `count` results, wrapping round. */
export function step(current: number, by: number, count: number): number {
  if (count === 0) return 0;
  return (((current + by) % count) + count) % count;
}
