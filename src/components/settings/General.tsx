import clsx from "clsx";
import { Moon, Sun, SunMoon } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { api, type SettingsInfo } from "../../lib/api";
import { MATCH_LABEL, START_LABEL, SUPER_KEY, hotkeyLabel } from "../../lib/platform";
import { useIndex } from "../../stores";
import { useUi, type ThemeMode } from "../../stores/ui";
import { Kbd } from "../SearchBar";
import { Switch } from "../Switch";
import { type Change, Section, Card, Row, Button } from "./parts";

const THEMES: { mode: ThemeMode; label: string; icon: typeof Sun }[] = [
  { mode: "system", label: MATCH_LABEL, icon: SunMoon },
  { mode: "light", label: "Light", icon: Sun },
  { mode: "dark", label: "Dark", icon: Moon },
];

export function Appearance() {
  const theme = useUi((s) => s.theme);
  const setTheme = useUi((s) => s.setTheme);
  return (
    <Section title="Appearance">
      <Card>
        <Row title="Theme" hint={`${MATCH_LABEL} follows your light or dark mode setting.`}>
          <div className="flex rounded-lg bg-paper-2 p-0.5">
            {THEMES.map(({ mode, label, icon: Icon }) => (
              <button
                type="button"
                key={mode}
                onClick={() => setTheme(mode)}
                aria-pressed={theme === mode}
                className={clsx(
                  "flex h-7 items-center gap-1.5 rounded-md px-2.5 text-[12.5px] transition-colors",
                  theme === mode
                    ? "bg-sheet font-medium text-ink shadow-[0_0_0_1px_var(--line),0_1px_2px_rgb(0_0_0/0.06)]"
                    : "text-graphite hover:text-ink",
                )}
              >
                <Icon className="size-3.5" strokeWidth={1.8} />
                {label}
              </button>
            ))}
          </div>
        </Row>
      </Card>
    </Section>
  );
}

export function Background({ info, change }: { info: SettingsInfo; change: Change }) {
  const setAutostart = (on: boolean) =>
    change(async () => {
      await api.setAutostart(on);
      const shell = useIndex.getState().shell;
      if (shell) useIndex.setState({ shell: { ...shell, autostart: on } });
    });

  return (
    <Section title="In the background">
      <Card>
        <Row
          title={START_LABEL}
          hint="Starts hidden in the tray and keeps the index current. About 6 MB of memory."
        >
          <Switch checked={info.autostart} onChange={setAutostart} label={START_LABEL} />
        </Row>
        <HotkeyRow info={info} change={change} />
      </Card>
    </Section>
  );
}

/** The key a hotkey can end in: a letter, a digit, F1–F12 or Space. */
function hotkeyKey(code: string): string | null {
  const m = /^(?:Key([A-Z])|Digit(\d)|(F(?:[1-9]|1[0-2]))|(Space))$/.exec(code);
  return m ? (m[1] ?? m[2] ?? m[3] ?? m[4]) : null;
}

/** Shows the quick-search hotkey and lets the user press a new one. */
function HotkeyRow({ info, change }: { info: SettingsInfo; change: Change }) {
  const toast = useUi((s) => s.toast);
  const [recording, setRecording] = useState(false);

  const save = (keys: string | null) =>
    change(async () => {
      const hotkey = await api.setHotkey(keys);
      const shell = useIndex.getState().shell;
      if (shell) useIndex.setState({ shell: { ...shell, hotkey } });
    });
  const saveRef = useRef(save);
  saveRef.current = save;

  useEffect(() => {
    if (!recording) return;
    const onKey = (e: KeyboardEvent) => {
      e.preventDefault();
      e.stopImmediatePropagation();
      if (e.key === "Escape") return setRecording(false);
      const key = hotkeyKey(e.code);
      if (!key) return; // still holding only Ctrl / Alt / Shift
      if (!e.ctrlKey && !e.altKey && !e.metaKey) {
        toast(`Hold Ctrl, Alt or the ${SUPER_KEY} key as well, so typing doesn't trigger it.`, "error");
        return;
      }
      const mods = [e.ctrlKey && "Ctrl", e.altKey && "Alt", e.shiftKey && "Shift", e.metaKey && "Super"];
      setRecording(false);
      saveRef.current([...mods.filter(Boolean), key].join("+"));
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [recording, toast]);

  return (
    <Row
      title="Quick search from any app"
      hint={
        recording
          ? "Press the keys you want, for example Ctrl+Alt+F. Esc cancels."
          : info.hotkeyCustom
            ? "Your own shortcut. Reset goes back to Alt+Space."
            : info.hotkey
              ? "Alt+Space is used when free, otherwise Ctrl+Shift+Space or Ctrl+Alt+P."
              : "Alt+Space, Ctrl+Shift+Space and Ctrl+Alt+P are all taken by other apps. Choose your own."
      }
    >
      <Kbd className="h-6 px-2 text-[12px] text-ink-2">
        {recording ? "Press keys…" : (info.hotkey ? hotkeyLabel(info.hotkey) : "Unavailable")}
      </Kbd>
      {info.hotkeyCustom && !recording && <Button onClick={() => saveRef.current(null)}>Reset</Button>}
      <Button onClick={() => setRecording((r) => !r)}>{recording ? "Cancel" : "Change"}</Button>
    </Row>
  );
}
