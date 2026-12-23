import { useCallback, useEffect, useState } from "react";
import { api, type SettingsInfo } from "../../lib/api";
import { useIndex } from "../../stores";
import { useUi } from "../../stores/ui";
import { Locations } from "./Locations";
import { Formats } from "./Formats";
import { Exclusions } from "./Exclusions";
import { Appearance, Background } from "./General";
import { IndexSection } from "./IndexSection";
import { About } from "./About";

export default function SettingsView() {
  const revision = useIndex((s) => s.revision);
  const scanning = useIndex((s) => s.scanning);
  const refreshOverview = useIndex((s) => s.refresh);
  const touched = useIndex((s) => s.touched);
  const startScan = useIndex((s) => s.startScan);
  const toast = useUi((s) => s.toast);
  const [info, setInfo] = useState<SettingsInfo | null>(null);

  const load = useCallback(() => {
    api.getSettings().then(setInfo, (e) => toast(String(e), "error"));
  }, [toast]);

  // Reload after scans and live changes (document counts, index size).
  useEffect(load, [load, revision, scanning]);

  /** Runs a change, then refreshes this page and the rest of the app. True if it worked. */
  const change = async (fn: () => Promise<unknown>, rescan = false) => {
    try {
      await fn();
      if (rescan) await startScan();
      touched();
      load();
      return true;
    } catch (e) {
      toast(String(e), "error");
      return false;
    }
  };

  if (!info) return null;

  return (
    <div className="h-full overflow-y-auto animate-fade">
      <div className="mx-auto max-w-[760px] px-8 pb-16 pt-6">
        <h1 className="font-display text-[26px] font-semibold tracking-[-0.02em] text-ink">Settings</h1>
        <p className="mt-1 text-[13px] text-graphite">
          Paperlight only reads your files. Nothing here moves, renames or deletes anything on disk.
        </p>

        <Locations info={info} change={change} refreshOverview={refreshOverview} />
        <Formats />
        <Exclusions info={info} change={change} />
        <Appearance />
        <Background info={info} change={change} />
        <IndexSection info={info} change={change} />
        <About />
      </div>
    </div>
  );
}
