import { open } from "@tauri-apps/plugin-dialog";
import { useState } from "react";
import { api, type SettingsInfo } from "../../lib/api";
import { plural } from "../../lib/format";
import { IS_WINDOWS, SEP } from "../../lib/platform";
import { useUi } from "../../stores/ui";
import { type Change, Section, Card, Note, Button, RemoveButton } from "./parts";

/** Human description of an exclusion pattern (see filters.rs for the rules). */
function describe(pattern: string): string {
  if (pattern.startsWith("?:\\")) return "Top of every drive";
  if (pattern.includes(SEP) || (IS_WINDOWS && pattern.includes(":"))) return "This folder and everything in it";
  return "Any folder with this name";
}

export function Exclusions({ info, change }: { info: SettingsInfo; change: Change }) {
  const [pattern, setPattern] = useState("");
  const toast = useUi((s) => s.toast);

  const add = async (value: string) => {
    const p = value.trim();
    if (!p) return;
    const added = await change(async () => {
      const removed = await api.addExclusion(p);
      if (removed > 0) toast(`${plural(removed, "document")} removed from Paperlight`);
    });
    if (added) setPattern("");
  };

  const choose = async () => {
    const picked = await open({ directory: true, multiple: false, title: "Choose a folder to skip" });
    if (typeof picked === "string") add(picked);
  };

  return (
    <Section title="Excluded folders" description="Folders Paperlight never looks inside.">
      <Card>
        <div className="max-h-[300px] divide-y divide-line overflow-y-auto">
          {info.exclusions.map((p) => (
            <div key={p} className="group flex h-10 items-center gap-3 px-4">
              <span className="min-w-0 flex-1 truncate font-mono text-[12px] text-ink">
                {p.startsWith("?:\\") ? (
                  <>
                    <span className="text-pencil">?:\</span>
                    {p.slice(3)}
                  </>
                ) : (
                  p
                )}
              </span>
              <span className="shrink-0 text-[12px] text-pencil">{describe(p)}</span>
              <RemoveButton title="Index this again" onClick={() => change(() => api.removeExclusion(p), true)} />
            </div>
          ))}
        </div>
        <div className="flex gap-2 bg-paper-2 px-4 py-3">
          <input
            value={pattern}
            onChange={(e) => setPattern(e.target.value)}
            onKeyDown={(e) => e.key === "Enter" && add(pattern)}
            placeholder={`Folder name (build) or full path (${IS_WINDOWS ? "D:\\Archive" : "/data/archive"})`}
            spellCheck={false}
            className="h-8 min-w-0 flex-1 rounded-md border border-line-strong bg-sheet px-2.5 text-[12.5px] text-ink outline-none placeholder:text-pencil focus:border-ink"
          />
          <Button onClick={() => add(pattern)} disabled={!pattern.trim()}>
            Add
          </Button>
          <Button onClick={choose}>Choose folder…</Button>
        </div>
      </Card>
      <Note>
        {IS_WINDOWS ? "The Recycle Bin and folders" : "Folders"} whose names start with $ or a dot
        are always skipped. You can also right-click any document and choose Exclude folder.
      </Note>
    </Section>
  );
}
