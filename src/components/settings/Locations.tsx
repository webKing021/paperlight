import { open } from "@tauri-apps/plugin-dialog";
import clsx from "clsx";
import { Folder, HardDrive, Plus } from "lucide-react";
import { useState } from "react";
import { api, type RootInfo, type SettingsInfo } from "../../lib/api";
import { plural } from "../../lib/format";
import { useIndex } from "../../stores";
import { Switch } from "../Switch";
import { type Change, Section, Card, Row, Note, Button, IconBox, RemoveButton } from "./parts";

export function Locations({
  info,
  change,
  refreshOverview,
}: {
  info: SettingsInfo;
  change: Change;
  refreshOverview: () => Promise<void>;
}) {
  const [confirm, setConfirm] = useState<number | null>(null);
  const watchLimited = useIndex((s) => s.overview?.watchLimited);

  const add = async () => {
    const picked = await open({ directory: true, multiple: true, title: "Choose folders to index" });
    const paths = Array.isArray(picked) ? picked : picked ? [picked] : [];
    if (paths.length === 0) return;
    await change(async () => {
      for (const path of paths) await api.addRoot(path);
    }, true);
    refreshOverview();
  };

  return (
    <Section
      title="Locations"
      description="Drives and folders Paperlight keeps an eye on."
      action={
        <Button onClick={add}>
          <Plus className="size-3.5" strokeWidth={2.2} />
          Add folder
        </Button>
      }
    >
      <Card>
        {info.roots.length === 0 && <Row title="No locations yet" hint="Add a folder to index." />}
        {info.roots.map((root) =>
          confirm === root.id ? (
            <div key={root.id} className="flex items-center gap-3 bg-paper-2 px-4 py-3">
              <span className="flex-1 text-[12.5px] leading-relaxed text-ink-2">
                Remove <span className="font-medium text-ink">{root.path}</span> and its{" "}
                {root.count.toLocaleString()} documents from Paperlight? Favourites and tags on
                them are lost. Your files stay where they are.
              </span>
              <Button onClick={() => setConfirm(null)}>Keep</Button>
              <Button tone="danger" onClick={() => change(() => api.removeRoot(root.id))}>
                Remove
              </Button>
            </div>
          ) : (
            <LocationRow
              key={root.id}
              root={root}
              onToggle={(on) => change(() => api.setRootEnabled(root.id, on), on)}
              onRemove={() => setConfirm(root.id)}
            />
          ),
        )}
      </Card>
      <Note>Paused locations keep what is already indexed but aren't watched or rescanned.</Note>
      {watchLimited && (
        <Note>
          Linux limits how many folders can be watched, and that limit is reached. Changes in the
          folders left over show up within about 15 minutes instead of at once. To raise the
          limit, run this in a terminal, then quit Paperlight from the tray and open it again:
          <code className="mt-1.5 block select-all break-all rounded-md bg-paper-2 px-3 py-2 text-ink-2">
            echo fs.inotify.max_user_watches=1048576 | sudo tee /etc/sysctl.d/60-paperlight.conf && sudo sysctl --system
          </code>
        </Note>
      )}
    </Section>
  );
}

function LocationRow({
  root,
  onToggle,
  onRemove,
}: {
  root: RootInfo;
  onToggle: (on: boolean) => void;
  onRemove: () => void;
}) {
  const drive = /^[A-Za-z]:\\$/.test(root.path) ? root.path.slice(0, 2) : null;
  return (
    <Row
      icon={
        <IconBox>
          {drive ? <HardDrive className="size-4" strokeWidth={1.7} /> : <Folder className="size-4" strokeWidth={1.7} />}
        </IconBox>
      }
      title={<span className={clsx(!root.enabled && "text-pencil")}>{drive ? `Local disk (${drive})` : root.path}</span>}
      hint={`${plural(root.count, "document")}${root.enabled ? "" : " · paused"}`}
    >
      <RemoveButton title="Remove location" onClick={onRemove} />
      <Switch checked={root.enabled} onChange={onToggle} label={`Watch ${root.path}`} />
    </Row>
  );
}
