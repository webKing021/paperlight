import clsx from "clsx";
import { Check } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { api, type FormatInfo } from "../../lib/api";
import { FILE_KINDS, KIND_ORDER } from "../../lib/fileKinds";
import { plural } from "../../lib/format";
import { useIndex } from "../../stores";
import { useUi } from "../../stores/ui";
import { FileIcon } from "../FileIcon";
import { Switch } from "../Switch";
import { Section, Card, Note, Button } from "./parts";

/**
 * Which formats are indexed. Changes are staged and applied together, because turning a
 * format off removes its documents (with their favourites and tags) from the index.
 */
export function Formats() {
  const revision = useIndex((s) => s.revision);
  const startScan = useIndex((s) => s.startScan);
  const touched = useIndex((s) => s.touched);
  const toast = useUi((s) => s.toast);
  const [formats, setFormats] = useState<FormatInfo[] | null>(null);
  const [draft, setDraft] = useState<Set<string>>(new Set());
  const [busy, setBusy] = useState(false);

  // The counts follow the index. What was switched but not applied yet stays as it is.
  const loaded = useRef(false);
  useEffect(() => {
    api.listFormats().then((list) => {
      setFormats(list);
      if (!loaded.current) setDraft(new Set(list.filter((f) => !f.enabled).map((f) => f.ext)));
      loaded.current = true;
    }, (e) => toast(String(e), "error"));
  }, [revision, toast]);

  if (!formats) return null;

  const saved = new Set(formats.filter((f) => !f.enabled).map((f) => f.ext));
  const turnedOff = formats.filter((f) => draft.has(f.ext) && !saved.has(f.ext));
  const turnedOn = formats.filter((f) => !draft.has(f.ext) && saved.has(f.ext));
  const dirty = turnedOff.length + turnedOn.length > 0;
  const removes = turnedOff.reduce((n, f) => n + f.count, 0);
  const noneLeft = draft.size === formats.length;

  const toggle = (exts: string[], off: boolean) =>
    setDraft((d) => {
      const next = new Set(d);
      for (const e of exts) {
        if (off) next.add(e);
        else next.delete(e);
      }
      return next;
    });

  const apply = async () => {
    setBusy(true);
    try {
      const removed = await api.setFormats([...draft]);
      if (removed > 0) toast(`${plural(removed, "document")} removed from Paperlight`);
      if (turnedOn.length > 0) await startScan();
      touched();
    } catch (e) {
      toast(String(e), "error");
    } finally {
      setBusy(false);
    }
  };

  return (
    <Section title="File formats" description="Only the formats you keep on are scanned, watched and shown.">
      <Card>
        {KIND_ORDER.map((kind) => {
          const group = formats.filter((f) => f.kind === kind);
          const exts = group.map((f) => f.ext);
          const onCount = exts.filter((e) => !draft.has(e)).length;
          return (
            <div key={kind} className="flex items-start gap-3.5 px-4 py-3">
              <FileIcon kind={kind} size={32} />
              <div className="min-w-0 flex-1">
                <div className="flex h-5 items-center text-[13px] text-ink">{FILE_KINDS[kind].label}</div>
                <div className="mt-2 flex flex-wrap gap-1.5">
                  {group.map((f) => {
                    const on = !draft.has(f.ext);
                    return (
                      <button
                        type="button"
                        key={f.ext}
                        aria-pressed={on}
                        onClick={() => toggle([f.ext], on)}
                        title={f.readsText ? undefined : "Found by name only; the text isn't read"}
                        className={clsx(
                          "flex h-7 items-center gap-1.5 rounded-md border px-2 text-[12px] transition-colors",
                          on
                            ? "border-line-strong bg-selected text-ink"
                            : "border-dashed border-line-strong text-pencil hover:text-graphite",
                        )}
                      >
                        {on && <Check className="size-3" strokeWidth={2.4} />}
                        .{f.ext}
                        {!f.readsText && <span className="text-pencil">*</span>}
                        <span className="tabular-nums text-pencil">{f.count.toLocaleString()}</span>
                      </button>
                    );
                  })}
                </div>
              </div>
              <Switch
                checked={onCount > 0}
                onChange={(on) => toggle(exts, !on)}
                label={`Index ${FILE_KINDS[kind].label} files`}
              />
            </div>
          );
        })}
      </Card>
      <Note>
        * Found by name only; the text inside isn't read. Text files (.txt, .md) start switched
        off, because most PCs hold thousands of them that aren't documents.
      </Note>
      {dirty && (
        <div className="mt-3 flex items-center gap-3 rounded-lg border border-line-strong bg-paper-2 px-4 py-3 animate-rise">
          <p className="flex-1 text-[12.5px] leading-snug text-ink-2">
            {noneLeft
              ? "Keep at least one format."
              : [
                  turnedOff.length > 0 &&
                    `Removes ${plural(removes, "document")} (with their favourites and tags)`,
                  turnedOn.length > 0 && "rescans to find the formats you added",
                ]
                  .filter(Boolean)
                  .join(" and ")
                  .replace(/^./, (c) => c.toUpperCase()) + "."}
          </p>
          <Button onClick={() => setDraft(saved)} disabled={busy}>
            Discard
          </Button>
          <Button tone="primary" onClick={apply} disabled={busy || noneLeft}>
            Apply
          </Button>
        </div>
      )}
    </Section>
  );
}
