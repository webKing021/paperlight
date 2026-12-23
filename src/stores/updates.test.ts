import { mockIPC } from "@tauri-apps/api/mocks";
import { beforeEach, expect, it, vi } from "vitest";
import { useUpdates } from "./updates";

let answer: () => unknown;
const available = { rid: 1, currentVersion: "1.2.4", version: "1.2.5", body: "New things", rawJson: {} };

beforeEach(() => {
  vi.useRealTimers();
  localStorage.clear();
  useUpdates.setState({ status: { state: "idle" }, dialogOpen: false });
  mockIPC((command) => {
    if (command === "plugin:updater|check") return answer();
    if (command === "shell_info") return { package: "deb" };
  });
});

it("announces a new version, and again only half a day after it was put off", async () => {
  answer = () => available;
  const { checkNow, closeDialog } = useUpdates.getState();
  await checkNow();
  expect(useUpdates.getState().dialogOpen).toBe(true);
  closeDialog();
  await checkNow();
  expect(useUpdates.getState().dialogOpen).toBe(false);
  expect(useUpdates.getState().status.state).toBe("available");
  vi.useFakeTimers({ now: Date.now() + 13 * 3_600_000, toFake: ["Date"] });
  await checkNow();
  expect(useUpdates.getState().dialogOpen).toBe(true);
});

it("mentions a failed check only when it was asked for", async () => {
  answer = () => {
    throw "offline";
  };
  await useUpdates.getState().checkNow();
  expect(useUpdates.getState().status.state).toBe("idle");
  await useUpdates.getState().checkNow(true);
  expect(useUpdates.getState().status).toEqual({ state: "error", message: "Couldn't check for updates: offline" });
});

it("leaves a running installation alone", async () => {
  let respond!: (value: unknown) => void;
  answer = () => new Promise((resolve) => (respond = resolve));
  const checking = useUpdates.getState().checkNow();
  await vi.waitFor(() => expect(respond).toBeTruthy());
  const status = { state: "downloading", version: "1.2.5", notes: "", received: 1, total: 2 } as const;
  useUpdates.setState({ status });
  respond(available);
  await checking;
  expect(useUpdates.getState().status).toEqual(status);
});
