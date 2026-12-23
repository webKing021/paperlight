import { useState } from "react";
import { api, type SettingsInfo } from "../../lib/api";
import { formatRelative, formatSize } from "../../lib/format";
import { useIndex } from "../../stores";
import { type Change, Section, Card, Button } from "./parts";

export function IndexSection({ info, change }: { info: SettingsInfo; change: Change }) {
  const overview = useIndex((s) => s.overview);
  const scanning = useIndex((s) => s.scanning);
  const startScan = useIndex((s) => s.startScan);
  const [confirmReset, setConfirmReset] = useState(false);
  const stats = overview?.stats;

  return (
    <Section title="Index" description="Rescans only write what changed. The live watcher normally makes them unnecessary.">
      <Card>
        <dl className="grid grid-cols-3 divide-x divide-line">
          <Stat label="Documents" value={(stats?.total ?? 0).toLocaleString()} />
          <Stat label="Index on disk" value={formatSize(info.indexBytes)} />
          <Stat
            label="Last full sync"
            value={overview?.lastScanAt ? formatRelative(overview.lastScanAt) : "Never"}
          />
        </dl>
        {confirmReset ? (
          <div className="bg-paper-2 px-4 py-3">
            <p className="text-[12.5px] leading-relaxed text-ink-2">
              Empty the index and scan again from scratch? Favourites, tags on documents and the
              open history are cleared. Locations, exclusions and tag names are kept. Your files
              are not touched.
            </p>
            <div className="mt-3 flex justify-end gap-2">
              <Button onClick={() => setConfirmReset(false)}>Cancel</Button>
              <Button
                tone="danger"
                onClick={() => {
                  setConfirmReset(false);
                  change(async () => {
                    await api.resetIndex();
                    useIndex.setState({ duplicates: null });
                  });
                }}
              >
                Reset index
              </Button>
            </div>
          </div>
        ) : (
          <div className="flex gap-2 px-4 py-3">
            <Button onClick={startScan} disabled={scanning}>
              {scanning ? "Scanning…" : "Rescan now"}
            </Button>
            <Button onClick={() => setConfirmReset(true)} disabled={scanning}>
              Reset index…
            </Button>
          </div>
        )}
      </Card>
    </Section>
  );
}

function Stat({ label, value }: { label: string; value: string }) {
  return (
    <div className="px-4 py-3">
      <dt className="text-[12px] text-pencil">{label}</dt>
      <dd className="mt-0.5 font-display text-[17px] font-semibold tabular-nums text-ink">{value}</dd>
    </div>
  );
}
