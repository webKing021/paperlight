import { observeElementRect, useVirtualizer } from "@tanstack/react-virtual";
import clsx from "clsx";
import {
  ArrowDown,
  ArrowLeft,
  ArrowUp,
  Check,
  ClipboardCopy,
  Copy,
  ExternalLink,
  FileSearch,
  FolderOpen,
  FolderX,
  Star,
} from "lucide-react";
import {
  useCallback,
  useEffect,
  useReducer,
  useRef,
  useState,
  type ReactNode,
} from "react";
import {
  copyFile,
  copyPath,
  dragOut,
  openFile,
  revealFile,
  tagWithNew,
  toggleFavourite,
  toggleTag,
} from "../lib/actions";
import type { FileRow, Page, SortKey, Tag } from "../lib/api";
import { formatDateTime, formatRelative, formatSize, plural } from "../lib/format";
import { useIndex } from "../stores";
import { useUi, type Sort } from "../stores/ui";
import { RowButton } from "./DocRow";
import { FileIcon } from "./FileIcon";
import { FolderChooser } from "./FolderChooser";
import { TagDot } from "./TagDot";

const PAGE_SIZE = 200;
/**
 * Search results arrive in smaller pages: each row with a matching passage costs the backend
 * a look inside that document, and only a screenful is visible at a time.
 */
const SEARCH_PAGE_SIZE = 50;
const ROW_HEIGHT = 50;
/** Search results have room for a line of matching text. */
const SEARCH_ROW_HEIGHT = 70;
const GRID = "grid-cols-[minmax(0,1fr)_120px_72px_96px]";

/**
 * The list only cares about its height. Ignoring width changes keeps it from re-rendering on
 * every frame while a side panel slides open or closed.
 */
const observeHeight: typeof observeElementRect = (instance, cb) => {
  let height = -1;
  return observeElementRect(instance, (rect) => {
    if (rect.height === height) return;
    height = rect.height;
    cb(rect);
  });
};

export type Fetcher = (offset: number, limit: number) => Promise<Page>;

/**
 * Loads a (possibly huge) result set page by page, only fetching pages that scroll into view.
 * Old pages stay visible until a reload arrives, so live updates don't flicker.
 */
function usePagedFiles(
  fetcher: Fetcher,
  key: string,
  revision: number,
  pageSize: number,
  /** Row to keep loaded even when it is scrolled away (-1: none). */
  keep: number,
  /** The same query was loaded again: rows may have moved. */
  onReload: () => void,
) {
  /** What is listed right now. Its `key` stays behind `key` until a new query is answered. */
  const [result, setResult] = useState<{ key: string; total: number; capped: boolean } | null>(null);
  const [error, setError] = useState<string | null>(null);
  /** Counts what arrived, so the list asks again for pages a reload has dropped. */
  const [version, arrived] = useReducer((x: number) => x + 1, 0);
  const pages = useRef(new Map<number, FileRow[]>());
  const loading = useRef(new Set<number>());
  const inView = useRef<number[]>([0]);
  const generation = useRef(0);
  const loadedKey = useRef<string | null>(null);
  const latest = useRef({ fetcher, keep, onReload });
  latest.current = { fetcher, keep, onReload };
  // Only ever changes together with `key` (search vs. browsing), which resets the pages.
  const size = useRef(pageSize);
  size.current = pageSize;

  const fetchPage = useCallback(
    (pageNo: number) => latest.current.fetcher(pageNo * size.current, size.current),
    [],
  );
  const pageOf = (index: number) => Math.floor(index / size.current);

  useEffect(() => {
    const gen = ++generation.current;
    // Same query, new data (edit or live change): reload the pages on screen so nothing blanks
    // out. A different query starts from the first page.
    const sameQuery = loadedKey.current === key;
    const wanted = new Set([0]); // always: what was just opened or changed moves to the top
    if (sameQuery) {
      inView.current.forEach((p) => wanted.add(p));
      if (latest.current.keep >= 0) wanted.add(pageOf(latest.current.keep));
    }
    Promise.all([...wanted].map((p) => fetchPage(p).then((page) => [p, page] as const))).then(
      (results) => {
        if (gen !== generation.current) return;
        pages.current = new Map(results.map(([p, page]) => [p, page.items]));
        loading.current = new Set();
        loadedKey.current = key;
        const { total, capped } = results[0][1];
        setResult({ key, total, capped });
        setError(null);
        if (sameQuery) latest.current.onReload();
        arrived();
      },
      (e) => {
        if (gen !== generation.current) return;
        loading.current = new Set(); // their answers are ignored now, so ask again
        // What is listed still answers this query, or it belongs to the one before.
        if (!sameQuery) {
          pages.current = new Map();
          loadedKey.current = null;
          setResult(null);
        }
        setError(String(e));
        arrived();
      },
    );
  }, [key, revision, fetchPage]);

  /** Tells which rows are on screen, and loads their pages. */
  const show = useCallback(
    (indexes: number[]) => {
      if (indexes.length === 0) return;
      inView.current = [...new Set(indexes.map(pageOf))];
      const gen = generation.current;
      for (const pageNo of inView.current) {
        if (pages.current.has(pageNo) || loading.current.has(pageNo)) continue;
        loading.current.add(pageNo);
        fetchPage(pageNo).then(
          (page) => {
            if (gen !== generation.current) return;
            pages.current.set(pageNo, page.items);
            arrived();
          },
          // Forget the failed attempt, so the page is asked for again when it next scrolls into
          // view instead of staying a row of placeholders for good.
          () => gen === generation.current && loading.current.delete(pageNo),
        );
      }
    },
    [fetchPage],
  );

  const getRow = useCallback(
    (index: number) => pages.current.get(pageOf(index))?.[index % size.current],
    [],
  );

  /** Where a document is in the loaded pages, or -1. */
  const indexOf = useCallback((id: number) => {
    for (const [pageNo, rows] of pages.current) {
      const at = rows.findIndex((row) => row.id === id);
      if (at >= 0) return pageNo * size.current + at;
    }
    return -1;
  }, []);

  return { result, error, version, getRow, indexOf, show };
}

interface FileListProps {
  fetcher: Fetcher;
  /** Changes whenever the query changes; resets paging and selection. */
  fetchKey: string;
  revision: number;
  title: string;
  emptyTitle: string;
  emptyHint: string;
  /** Terms to highlight in names and folders. */
  highlight?: string[];
  /** Select the first row automatically (search results: Enter opens the best match). */
  autoSelect?: boolean;
  /** More was typed than `fetchKey` says yet. */
  outdated?: boolean;
  /** Current sort, when the list can be sorted by clicking column headers. */
  sort?: Sort;
  onSort?: (key: SortKey) => void;
  /** Shown at the right of the title (e.g. a search box); stays visible when the list is empty. */
  toolbar?: ReactNode;
}

/** Whether a key press is meant for the list, and not for what has the focus. */
function isForList(e: KeyboardEvent): boolean {
  if (document.querySelector('[aria-modal="true"]')) return false;
  if (!(e.target instanceof Element)) return true;
  if (e.target.closest("input, textarea, select")) return e.target.matches("[data-moves-list]");
  return !(e.key === "Enter" && e.target.closest("button, a"));
}

interface MenuState {
  x: number;
  y: number;
  row: FileRow;
}

export function FileList(props: FileListProps) {
  const { fetcher, fetchKey, revision, title, emptyTitle, emptyHint, highlight, autoSelect, outdated } =
    props;
  const tags = useIndex((s) => s.tags);
  const [selected, setSelected] = useState(-1);
  const { result, error, version, getRow, indexOf, show } = usePagedFiles(
    fetcher,
    fetchKey,
    revision,
    highlight ? SEARCH_PAGE_SIZE : PAGE_SIZE,
    selected,
    // The selection belongs to a document, not to a place in the list.
    () => {
      const id = useUi.getState().selectedId;
      if (id !== null) setSelected(indexOf(id));
    },
  );
  const total = result?.total ?? (error ? 0 : null);
  /** The rows answer what was typed. Until then no key may act on them. */
  const ready = !outdated && result?.key === fetchKey;
  /** Enter, pressed before the results came: opens the best match as soon as they do. */
  const early = useRef<{ reveal: boolean } | null>(null);
  const [menu, setMenu] = useState<MenuState | null>(null);
  const scrollRef = useRef<HTMLDivElement>(null);
  const rowHeight = highlight ? SEARCH_ROW_HEIGHT : ROW_HEIGHT;

  const virtualizer = useVirtualizer({
    count: total ?? 0,
    getScrollElement: () => scrollRef.current,
    estimateSize: () => rowHeight,
    observeElementRect: observeHeight,
    overscan: 12,
  });
  const items = virtualizer.getVirtualItems();

  useEffect(() => show(items.map((item) => item.index)), [items, version, show]);

  // Tell the details panel which document is selected.
  const setSelectedId = useUi((s) => s.setSelectedId);
  const selectedRowId = selected >= 0 ? (getRow(selected)?.id ?? null) : null;
  useEffect(() => setSelectedId(selectedRowId), [selectedRowId, setSelectedId]);

  useEffect(() => {
    setSelected(autoSelect ? 0 : -1);
    virtualizer.scrollToOffset(0);
    virtualizer.measure();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [fetchKey]);

  useEffect(() => {
    const row = ready && early.current ? getRow(selected) : undefined;
    if (!row || !early.current) return;
    (early.current.reveal ? revealFile : openFile)(row);
    early.current = null;
  }, [ready, selected, version, getRow]);

  /** Opens the row menu under the selected row (keyboard). */
  const menuForSelected = useCallback(
    (row: FileRow) => {
      const box = scrollRef.current?.getBoundingClientRect();
      if (!box) return;
      const top = selected * rowHeight - (scrollRef.current?.scrollTop ?? 0);
      setMenu({ x: box.left + 240, y: box.top + top + rowHeight - 6, row });
    },
    [selected, rowHeight],
  );

  // ↑/↓ PgUp/PgDn move · Enter open · Ctrl+Enter show in folder · Ctrl+C copy the file ·
  // Ctrl+Shift+C copy path · Ctrl+D favourite · Ctrl+T tags
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      early.current = null; // any other key means something else is wanted now
      if (menu || e.defaultPrevented || !isForList(e)) return;
      if (!ready) {
        if (e.key === "Enter") early.current = { reveal: e.ctrlKey };
        return;
      }
      if (!total) return;
      const move = (to: number) => {
        e.preventDefault();
        // Enter should now open the document, not press the button that was clicked last.
        if (document.activeElement instanceof HTMLButtonElement) document.activeElement.blur();
        const next = Math.max(0, Math.min(total - 1, to));
        setSelected(next);
        virtualizer.scrollToIndex(next, { align: "auto" });
      };
      switch (e.key) {
        case "ArrowDown":
          return move(selected + 1);
        case "ArrowUp":
          return move(selected - 1);
        case "PageDown":
          return move(selected + 10);
        case "PageUp":
          return move(selected - 10);
      }
      const row = selected >= 0 ? getRow(selected) : undefined;
      if (!row) return;
      const key = e.key.toLowerCase();
      if (e.key === "Enter") {
        e.preventDefault();
        if (e.ctrlKey) revealFile(row);
        else openFile(row);
      } else if (e.ctrlKey && e.shiftKey && key === "c") {
        e.preventDefault();
        copyPath(row);
      } else if (e.ctrlKey && key === "c" && !window.getSelection()?.toString() && !inputSelection()) {
        // Plain Ctrl+C still copies text when some is selected (e.g. in the search box).
        e.preventDefault();
        copyFile(row);
      } else if (e.ctrlKey && !e.shiftKey && key === "d") {
        e.preventDefault();
        toggleFavourite(row);
      } else if (e.ctrlKey && !e.shiftKey && key === "t") {
        e.preventDefault();
        menuForSelected(row);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [total, selected, menu, ready, getRow, virtualizer, menuForSelected]);

  const header = (
    <div className="flex min-h-[52px] shrink-0 items-center gap-2.5 px-5 pb-1.5 pt-3">
      <h2 className="truncate font-display text-[17px] font-semibold tracking-[-0.01em] text-ink">{title}</h2>
      {total !== null && (
        <span className="shrink-0 pt-0.5 text-[12.5px] tabular-nums text-pencil">
          {result?.capped ? `${total.toLocaleString()}+ documents` : plural(total, "document")}
        </span>
      )}
      {props.toolbar && <div className="ml-auto shrink-0">{props.toolbar}</div>}
    </div>
  );

  if (total === 0) {
    const empty = error ? (
      <EmptyState title="Couldn't load your documents" hint={error} />
    ) : (
      <EmptyState title={emptyTitle} hint={emptyHint} />
    );
    if (!props.toolbar) return empty;
    return (
      <div className="flex h-full flex-col">
        {header}
        <div className="min-h-0 flex-1 border-t border-line">
          {empty}
        </div>
      </div>
    );
  }

  const tagById = new Map(tags.map((t) => [t.id, t]));

  return (
    <div className="flex h-full flex-col">
      {header}
      <div className={clsx("mx-2 grid h-8 shrink-0 items-center gap-4 border-b border-line px-3", GRID)}>
        <HeaderCell sortKey="name" sort={props.sort} onSort={props.onSort}>
          Name
        </HeaderCell>
        <HeaderCell sortKey="modified" sort={props.sort} onSort={props.onSort}>
          Modified
        </HeaderCell>
        <HeaderCell sortKey="size" align="right" sort={props.sort} onSort={props.onSort}>
          Size
        </HeaderCell>
        <span />
      </div>
      <div ref={scrollRef} className="min-h-0 flex-1 overflow-y-auto pt-1" onScroll={() => setMenu(null)}>
        <div className="relative w-full" style={{ height: virtualizer.getTotalSize() + 8 }}>
          {items.map((item) => {
            const row = getRow(item.index);
            return (
              <div
                key={item.key}
                className="absolute inset-x-0 px-2"
                style={{ height: item.size, transform: `translateY(${item.start}px)` }}
              >
                {row ? (
                  <Row
                    row={row}
                    rowTags={row.tags.map((id) => tagById.get(id)).filter((t): t is Tag => !!t)}
                    selected={selected === item.index}
                    highlight={highlight}
                    onSelect={() => setSelected(item.index)}
                    onMenu={(x, y) => {
                      setSelected(item.index);
                      setMenu({ x, y, row });
                    }}
                  />
                ) : (
                  <Placeholder />
                )}
              </div>
            );
          })}
        </div>
      </div>
      {menu && <ContextMenu menu={menu} tags={tags} onClose={() => setMenu(null)} />}
    </div>
  );
}

/** Shown while a page of rows is on its way. */
function Placeholder() {
  return (
    <div className="flex h-full items-center gap-3 px-3">
      <span className="h-[30px] w-[26px] rounded-[4px] bg-paper-2" />
      <span className="flex flex-col gap-1.5">
        <span className="h-3 w-56 rounded bg-paper-2" />
        <span className="h-2.5 w-36 rounded bg-paper-2" />
      </span>
    </div>
  );
}

export function EmptyState({ title, hint }: { title: string; hint: string }) {
  return (
    <div className="flex h-full flex-col items-center justify-center px-8 text-center animate-fade">
      <span className="mb-4 flex size-12 items-center justify-center rounded-full bg-paper-2 text-pencil">
        <FileSearch className="size-[22px]" strokeWidth={1.6} />
      </span>
      <p className="text-[14.5px] font-semibold text-ink">{title}</p>
      {hint && <p className="mt-1 max-w-sm text-[13px] leading-relaxed text-graphite">{hint}</p>}
    </div>
  );
}

function HeaderCell({
  sortKey,
  align,
  sort,
  onSort,
  children,
}: {
  sortKey: SortKey;
  align?: "right";
  sort?: Sort;
  onSort?: (key: SortKey) => void;
  children: ReactNode;
}) {
  const active = sort?.key === sortKey;
  const Arrow = sort?.ascending ? ArrowUp : ArrowDown;
  const base = "text-[12px] font-medium text-pencil";
  if (!onSort) {
    return <span className={clsx(base, align === "right" && "text-right")}>{children}</span>;
  }
  return (
    <button
      type="button"
      onClick={() => onSort(sortKey)}
      title={`Sort by ${String(children).toLowerCase()}`}
      className={clsx(
        base,
        "flex items-center gap-1 hover:text-ink",
        align === "right" && "justify-end",
        active && "text-ink-2",
      )}
    >
      {children}
      {active && <Arrow className="size-3" strokeWidth={2.2} />}
    </button>
  );
}

interface RowProps {
  row: FileRow;
  rowTags: Tag[];
  selected: boolean;
  highlight?: string[];
  onSelect: () => void;
  onMenu: (x: number, y: number) => void;
}

function Row({ row, rowTags, selected, highlight, onSelect, onMenu }: RowProps) {
  return (
    <div
      onClick={onSelect}
      onDoubleClick={() => openFile(row)}
      draggable
      onDragStart={(e) => dragOut(e, row)}
      onContextMenu={(e) => {
        e.preventDefault();
        onMenu(e.clientX, e.clientY);
      }}
      title={row.path}
      className={clsx(
        "group grid h-full cursor-default items-center gap-4 rounded-md px-3",
        GRID,
        selected ? "bg-selected" : "hover:bg-hover/70",
      )}
    >
      <div className="flex min-w-0 items-center gap-3">
        <FileIcon kind={row.kind} ext={row.ext} />
        <div className="min-w-0">
          <div className="flex min-w-0 items-center gap-2">
            <span className="truncate text-[13.5px] font-medium leading-5 text-ink">
              {mark(row.name, highlight)}
            </span>
            {row.isFavourite && (
              <Star className="size-3 shrink-0 fill-lamp text-lamp" strokeWidth={1.5} />
            )}
            {rowTags.slice(0, 3).map((t) => (
              <span
                key={t.id}
                className="flex shrink-0 items-center gap-1 rounded-full border border-line px-1.5 text-[11px] leading-[18px] text-graphite"
              >
                <TagDot color={t.color} className="size-1.5" />
                {t.name}
              </span>
            ))}
          </div>
          <div className="truncate text-[12px] leading-4 text-pencil">{mark(row.dir, highlight)}</div>
          {row.snippet && (
            <div className="mt-1 truncate text-[12.5px] leading-4 text-graphite">{snippet(row.snippet)}</div>
          )}
        </div>
      </div>
      <span className="truncate text-[12.5px] text-graphite" title={formatDateTime(row.modifiedAt)}>
        {formatRelative(row.modifiedAt)}
      </span>
      <span className="text-right text-[12.5px] tabular-nums text-graphite">{formatSize(row.size)}</span>
      <div
        className={clsx(
          "flex justify-end gap-0.5 transition-opacity duration-100",
          selected ? "opacity-100" : "opacity-0 focus-within:opacity-100 group-hover:opacity-100",
        )}
      >
        <RowButton
          title={row.isFavourite ? "Remove from favourites (Ctrl+D)" : "Add to favourites (Ctrl+D)"}
          onClick={() => toggleFavourite(row)}
        >
          <Star
            className={clsx("size-[15px]", row.isFavourite && "fill-lamp text-lamp")}
            strokeWidth={1.7}
          />
        </RowButton>
        <RowButton title="Show in folder (Ctrl+Enter)" onClick={() => revealFile(row)}>
          <FolderOpen className="size-[15px]" strokeWidth={1.7} />
        </RowButton>
        <RowButton title="Copy path (Ctrl+Shift+C)" onClick={() => copyPath(row)}>
          <ClipboardCopy className="size-[15px]" strokeWidth={1.7} />
        </RowButton>
      </div>
    </div>
  );
}

function ContextMenu({ menu, tags, onClose }: { menu: MenuState; tags: Tag[]; onClose: () => void }) {
  const [newTag, setNewTag] = useState("");
  const [excluding, setExcluding] = useState(false);
  const { row } = menu;

  useEffect(() => {
    const close = (e: Event) => {
      if (e instanceof KeyboardEvent && e.key !== "Escape") return;
      onClose();
    };
    window.addEventListener("mousedown", close);
    window.addEventListener("keydown", close);
    window.addEventListener("blur", close);
    return () => {
      window.removeEventListener("mousedown", close);
      window.removeEventListener("keydown", close);
      window.removeEventListener("blur", close);
    };
  }, [onClose]);

  const run = (fn: () => void) => () => {
    fn();
    onClose();
  };

  // Keep the menu inside the window.
  const height = 268 + Math.min(tags.length, 8) * 32;
  const x = Math.min(menu.x, window.innerWidth - 248);
  const y = Math.min(menu.y, window.innerHeight - height);

  const frame = "fixed z-50 rounded-lg border border-line bg-sheet p-1 shadow-pop animate-fade";

  if (excluding) {
    return (
      <div
        className={clsx(frame, "w-80")}
        style={{ left: Math.min(menu.x, window.innerWidth - 336), top: Math.max(8, y) }}
        onMouseDown={(e) => e.stopPropagation()}
      >
        <button
          type="button"
          onClick={() => setExcluding(false)}
          className="flex h-8 w-full items-center gap-2 rounded-md px-2.5 text-left text-[13px] font-medium text-ink hover:bg-hover"
        >
          <ArrowLeft className="size-3.5 text-graphite" />
          Stop indexing a folder
        </button>
        <p className="px-2.5 pb-1.5 text-[12px] leading-snug text-pencil">
          Its documents leave Paperlight. Nothing on disk changes; undo in Settings.
        </p>
        <div className="border-t border-line pt-1">
          <FolderChooser dir={row.dir} onDone={onClose} />
        </div>
      </div>
    );
  }

  return (
    <div
      className={clsx(frame, "w-60")}
      style={{ left: x, top: Math.max(8, y) }}
      onMouseDown={(e) => e.stopPropagation()}
    >
      <MenuItem icon={<ExternalLink className="size-4" />} hint="Enter" onClick={run(() => openFile(row))}>
        Open
      </MenuItem>
      <MenuItem icon={<FolderOpen className="size-4" />} hint="Ctrl+Enter" onClick={run(() => revealFile(row))}>
        Show in folder
      </MenuItem>
      <MenuItem icon={<Copy className="size-4" />} hint="Ctrl+C" onClick={run(() => copyFile(row))}>
        Copy file
      </MenuItem>
      <MenuItem icon={<ClipboardCopy className="size-4" />} hint="Ctrl+Shift+C" onClick={run(() => copyPath(row))}>
        Copy path
      </MenuItem>
      <MenuItem
        icon={<Star className={clsx("size-4", row.isFavourite && "fill-lamp text-lamp")} />}
        hint="Ctrl+D"
        onClick={run(() => toggleFavourite(row))}
      >
        {row.isFavourite ? "Remove favourite" : "Add to favourites"}
      </MenuItem>
      <MenuItem icon={<FolderX className="size-4" />} onClick={() => setExcluding(true)}>
        Exclude folder…
      </MenuItem>

      <div className="-mx-1 my-1 border-t border-line" />
      <div className="px-2.5 pb-1 pt-1 text-[11.5px] font-semibold text-pencil">Tags</div>
      <div className="max-h-64 overflow-y-auto">
        {tags.map((tag) => {
          const on = row.tags.includes(tag.id);
          return (
            <MenuItem
              key={tag.id}
              icon={<TagDot color={tag.color} />}
              hint={on ? <Check className="size-4 text-ink" /> : undefined}
              onClick={run(() => toggleTag(row, tag.id))}
            >
              <span className="truncate">{tag.name}</span>
            </MenuItem>
          );
        })}
      </div>
      <input
        value={newTag}
        onChange={(e) => setNewTag(e.target.value)}
        onKeyDown={(e) => {
          e.stopPropagation();
          if (e.key === "Enter" && newTag.trim()) {
            tagWithNew(row, newTag);
            onClose();
          }
          if (e.key === "Escape") onClose();
        }}
        autoFocus={tags.length === 0}
        maxLength={40}
        placeholder="New tag…"
        className="mt-0.5 h-8 w-full rounded-md border border-transparent bg-transparent px-2.5 text-[13px] text-ink outline-none placeholder:text-pencil focus:border-line-strong focus:bg-paper"
      />
    </div>
  );
}

function MenuItem({
  icon,
  hint,
  onClick,
  children,
}: {
  icon: ReactNode;
  hint?: ReactNode;
  onClick: () => void;
  children: ReactNode;
}) {
  return (
    <button
      type="button"
      onClick={onClick}
      className="flex h-8 w-full items-center gap-2.5 rounded-md px-2.5 text-left text-[13px] text-ink hover:bg-hover"
    >
      <span className="flex w-4 justify-center text-graphite">{icon}</span>
      <span className="flex min-w-0 flex-1 items-center">{children}</span>
      {hint && <span className="ml-auto text-[11.5px] text-pencil">{hint}</span>}
    </button>
  );
}

/** True when text is selected inside the focused input (so Ctrl+C should copy that text). */
function inputSelection(): boolean {
  const el = document.activeElement;
  return el instanceof HTMLInputElement && el.selectionStart !== el.selectionEnd;
}

/** Renders a text passage whose matched words are wrapped in \u0002 … \u0003. */
function snippet(text: string): ReactNode {
  return text.split("\u0002").map((part, i) => {
    if (i === 0) return part;
    const [hit, rest = ""] = part.split("\u0003");
    return (
      <span key={i}>
        <mark className="rounded-[3px] bg-lamp-wash px-px text-ink">{hit}</mark>
        {rest}
      </span>
    );
  });
}

/** Lower case without accents, letter by letter, so that positions stay the same. */
const fold = (s: string) =>
  s.toLowerCase().replace(/[\u00c0-\u024f\u1e00-\u1eff]/g, (c) => c.normalize("NFD")[0]);

/** Wraps occurrences of `terms` in <mark>, whatever their case and accents. */
function mark(text: string, terms?: string[]): ReactNode {
  const needles = terms?.map(fold).filter((t) => t.length > 0);
  if (!needles?.length) return text;
  const lower = fold(text);
  const hits: [number, number][] = [];
  for (const t of needles) {
    let from = 0;
    for (;;) {
      const at = lower.indexOf(t, from);
      if (at < 0) break;
      hits.push([at, at + t.length]);
      from = at + t.length;
    }
  }
  if (!hits.length) return text;
  hits.sort((a, b) => a[0] - b[0]);
  const out: ReactNode[] = [];
  let pos = 0;
  for (const [start, end] of hits) {
    if (end <= pos) continue;
    const s = Math.max(start, pos);
    if (s > pos) out.push(text.slice(pos, s));
    out.push(
      <mark key={s} className="rounded-[3px] bg-lamp-wash px-px text-inherit">
        {text.slice(s, end)}
      </mark>,
    );
    pos = end;
  }
  if (pos < text.length) out.push(text.slice(pos));
  return out;
}
