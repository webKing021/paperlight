import type { Root } from "./api";
import { CASE_MATTERS, SEP } from "./platform";

/** Without trailing separators ("D:\\" → "D:", "/" → ""). */
const trim = (p: string) => {
  let end = p.length;
  while (end > 0 && p[end - 1] === SEP) end--;
  return p.slice(0, end);
};

/** True when `child` is `parent` or lies below it, compared like the index does. */
export function isWithin(child: string, parent: string): boolean {
  const [c, p] = [child, parent].map((path) => (CASE_MATTERS ? trim(path) : trim(path).toLowerCase()));
  return c === p || c.startsWith(p + SEP);
}

/**
 * Folders that could be excluded for a document in `dir`: its own folder and every parent
 * down to (not including) the location it belongs to, outermost first.
 * "D:\DevTools\gh\share" in location "D:\" → ["D:\DevTools", "D:\DevTools\gh", "D:\DevTools\gh\share"].
 */
export function excludableFolders(dir: string, roots: Root[]): string[] {
  const root = roots
    .filter((r) => isWithin(dir, r.path))
    .sort((a, b) => b.path.length - a.path.length)[0];
  if (!root) return [];
  const stop = trim(root.path).length;
  const out: string[] = [];
  let current = trim(dir);
  while (current.length > stop) {
    out.push(current);
    const cut = current.lastIndexOf(SEP);
    if (cut < 0) break;
    current = current.slice(0, cut);
  }
  return out.reverse();
}

/** Splits a path into the parent part and the last folder name, for display. */
export function splitLast(path: string): [string, string] {
  const p = trim(path);
  const cut = p.lastIndexOf(SEP);
  return cut < 0 ? ["", p] : [p.slice(0, cut + 1), p.slice(cut + 1)];
}
