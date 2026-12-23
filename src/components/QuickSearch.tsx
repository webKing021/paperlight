import { getCurrentWindow } from "@tauri-apps/api/window";
import clsx from "clsx";
import { Search } from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";
import { api, type FileRow } from "../lib/api";
import { formatRelative } from "../lib/format";
import { useDebounced } from "../lib/useDebounced";
import { useApplyTheme } from "../lib/useTheme";
import { FileIcon } from "./FileIcon";
import { Mark } from "./Mark";
import { Kbd } from "./SearchBar";

const LIMIT = 7;

/**
 * The global-hotkey launcher: a small floating search box. Type, ↵ to open, esc to dismiss.
 * With an empty query it shows what you opened most recently.
 */
export function QuickSearch() {
  useApplyTheme();
  const [text, setText] = useState("");
  const query = useDebounced(text.trim(), 60);
  const [rows, setRows] = useState<FileRow[]>([]);
  const [selected, setSelected] = useState(0);
  const [error, setError] = useState<string | null>(null);
  /** What the list shows when nothing is typed. */
  const [idle, setIdle] = useState<"opened" | "changed" | null>(null);
  const inputRef = useRef<HTMLInputElement>(null);

  /** Counts requests, so a slow answer never replaces a newer one. */
  const request = useRef(0);
  /** The query an Enter is waiting for, pressed before its results came. */
  const waiting = useRef<string | null>(null);
  /** The query `rows` belong to. */
  const [shown, setShown] = useState<string | null>(null);

  const load = useCallback(async (q: string): Promise<FileRow[]> => {
    const id = ++request.current;
    try {
      let from: typeof idle = null;
      let items: FileRow[];
      if (q) {
        items = (await api.searchFiles({ text: q, limit: LIMIT })).items;
      } else {
        from = "opened";
        items = (await api.listFiles({ opened: true, sort: "opened", limit: LIMIT })).items;
        if (items.length === 0) {
          from = "changed";
          items = (await api.listFiles({ sort: "modified", limit: LIMIT })).items;
        }
      }
      if (id === request.current) {
        setRows(items);
        setIdle(from);
        setShown(q);
        setSelected(0);
      }
      return items;
    } catch (e) {
      if (id === request.current) setError(String(e));
      return [];
    }
  }, []);

  useEffect(() => {
    load(query);
  }, [query, load]);

  // Every time the window appears: fresh results, input focused and selected.
  useEffect(() => {
    const win = getCurrentWindow();
    const focusInput = () => {
      inputRef.current?.focus();
      inputRef.current?.select();
    };
    focusInput();
    const unlisten = win.onFocusChanged(({ payload: focused }) => {
      if (focused) {
        setError(null);
        load(inputRef.current?.value.trim() ?? "");
        focusInput();
      } else {
        api.hideQuick();
      }
    });
    return () => {
      unlisten.then((f) => f());
    };
  }, [load]);

  const run = async (row: FileRow, reveal: boolean) => {
    try {
      await (reveal ? api.revealFile(row.id) : api.openFile(row.id));
      setText("");
      api.hideQuick();
    } catch (e) {
      setError(String(e));
      load(query);
    }
  };

  const onKeyDown = async (e: React.KeyboardEvent) => {
    const reveal = e.ctrlKey;
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      const step = e.key === "ArrowDown" ? 1 : -1;
      setSelected((s) => Math.max(0, Math.min(rows.length - 1, s + step)));
    } else if (e.key === "Enter") {
      e.preventDefault();
      if (e.shiftKey) {
        api.showMain();
        api.hideQuick();
        return;
      }
      // Typed faster than the results came: wait for them, never open what was listed before.
      const q = text.trim();
      let row = rows[selected];
      if (q !== shown) {
        if (waiting.current === q) return;
        waiting.current = q;
        [row] = await load(q);
        if (waiting.current === q) waiting.current = null;
        if (inputRef.current?.value.trim() !== q) return; // changed or cleared meanwhile
      }
      if (row) run(row, reveal);
    } else if (e.key === "Escape") {
      e.preventDefault();
      if (text) setText("");
      else api.hideQuick();
    }
  };

  const heading =
    idle === "opened" ? "Recently opened" : idle === "changed" ? "Recently changed" : rows.length ? "Best matches" : "";

  return (
    <div className="h-screen">
      <div className="flex h-full flex-col overflow-hidden bg-paper">
        <label className="flex h-[58px] shrink-0 items-center gap-3 border-b border-line px-5">
          <Search className="size-5 text-pencil" strokeWidth={1.8} />
          <input
            ref={inputRef}
            autoFocus
            value={text}
            onChange={(e) => {
              setError(null);
              setText(e.target.value);
            }}
            onKeyDown={onKeyDown}
            placeholder="Find any document…"
            spellCheck={false}
            className="h-full flex-1 bg-transparent font-display text-[17px] text-ink outline-none placeholder:text-pencil focus-visible:outline-none"
          />
          <Mark className="size-5" />
        </label>

        <div className="px-5 pb-1 pt-3 text-[11.5px] font-semibold text-pencil">{heading}</div>
        <ul className="min-h-0 flex-1 overflow-hidden px-2">
          {rows.map((row, i) => (
            <li
              key={row.id}
              onMouseMove={() => setSelected(i)}
              onClick={() => run(row, false)}
              className={clsx(
                "flex h-[48px] cursor-default items-center gap-3 rounded-md px-3",
                i === selected && "bg-selected",
              )}
            >
              <FileIcon kind={row.kind} ext={row.ext} size={28} />
              <span className="min-w-0 flex-1">
                <span className="block truncate text-[13.5px] font-medium leading-5 text-ink">{row.name}</span>
                <span className="block truncate text-[12px] leading-4 text-pencil">{row.dir}</span>
              </span>
              <span className="shrink-0 text-[12px] text-graphite">{formatRelative(row.modifiedAt)}</span>
            </li>
          ))}
          {!rows.length && query && (
            <li className="px-3 py-6 text-[13px] text-graphite">No documents match “{query}”.</li>
          )}
        </ul>

        {error && <div className="px-5 pb-1 text-[12px] text-danger">{error}</div>}
        <div className="flex shrink-0 items-center gap-4 border-t border-line bg-paper-2 px-5 py-2 text-[12px] text-pencil">
          <Hint keys="↵">open</Hint>
          <Hint keys="Ctrl ↵">show in folder</Hint>
          <Hint keys="Shift ↵">open Paperlight</Hint>
          <span className="ml-auto">
            <Hint keys="Esc">close</Hint>
          </span>
        </div>
      </div>
    </div>
  );
}

function Hint({ keys, children }: { keys: string; children: string }) {
  return (
    <span className="flex items-center gap-1.5">
      <Kbd className="h-[18px] px-1 text-[10.5px]">{keys}</Kbd>
      {children}
    </span>
  );
}
