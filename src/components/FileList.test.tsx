import { mockIPC } from "@tauri-apps/api/mocks";
import { act, fireEvent, render, screen } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { type Page } from "../lib/api";
import { useUi } from "../stores/ui";
import { later, page, row } from "../test/helpers";
import { FileList, type Fetcher } from "./FileList";

let opened: number[];

beforeEach(() => {
  opened = [];
  useUi.setState({ selectedId: null });
  mockIPC((command, args) => {
    if (command === "open_file") opened.push((args as { id: number }).id);
    if (command === "list_tags") return [];
  });
});

const list = (fetchKey: string, fetcher: Fetcher, more: Partial<Parameters<typeof FileList>[0]> = {}) => (
  <FileList
    fetchKey={fetchKey}
    fetcher={fetcher}
    revision={0}
    title="Best matches"
    emptyTitle="Nothing"
    emptyHint=""
    highlight={[]}
    autoSelect
    {...more}
  />
);
const press = (key: string, target: Element = document.body) => act(async () => void fireEvent.keyDown(target, { key }));
const settle = () => act(async () => {});

describe("Enter", () => {
  it("opens the best match", async () => {
    render(list("tax", async () => page([row(1), row(2)])));
    await settle();
    await press("Enter");
    expect(opened).toEqual([1]);
  });

  it("waits for the results of what was typed last", async () => {
    const view = render(list("tax", async () => page([row(1)])));
    await settle();
    const answer = later<Page>();
    view.rerender(list("tax", async () => page([row(1)]), { outdated: true }));
    await press("Enter");
    view.rerender(list("invoice", () => answer.promise));
    await settle();
    expect(opened).toEqual([]);
    await answer.resolve(page([row(7), row(8)]));
    expect(opened).toEqual([7]);
  });

  it("is forgotten when typing goes on", async () => {
    const answer = later<Page>();
    render(list("tax", () => answer.promise));
    await press("Enter");
    await press("i");
    await answer.resolve(page([row(7)]));
    expect(opened).toEqual([]);
  });

  it("is left to a button that has the focus", async () => {
    render(
      <>
        <button>Settings</button>
        {list("tax", async () => page([row(1)]))}
      </>,
    );
    await settle();
    await press("Enter", screen.getByText("Settings"));
    expect(opened).toEqual([]);
  });
});

describe("the selection", () => {
  it("stays on its document when the list changes", async () => {
    const view = render(list("all", async () => page([row(1), row(2)])));
    await settle();
    await press("ArrowDown");
    expect(useUi.getState().selectedId).toBe(2);
    view.rerender(list("all", async () => page([row(9), row(1), row(2)]), { revision: 1 }));
    await settle();
    expect(useUi.getState().selectedId).toBe(2);
    await press("Enter");
    expect(opened).toEqual([2]);
  });

  it("is the best match, even when the index changes before the results arrive", async () => {
    const view = render(list("tax", async () => page([row(1), row(2)])));
    await settle();
    const [first, second] = [later<Page>(), later<Page>()];
    view.rerender(list("invoice", () => first.promise));
    view.rerender(list("invoice", () => second.promise, { revision: 1 }));
    await second.resolve(page([row(7), row(1)]));
    await first.resolve(page([row(5)]));
    expect(useUi.getState().selectedId).toBe(7);
  });
});

describe("a failed search", () => {
  it("shows why, not the results of the one before", async () => {
    const view = render(list("tax", async () => page([row(1, "Tax.pdf")])));
    await settle();
    view.rerender(list("invoice", async () => Promise.reject("The index is locked")));
    await settle();
    expect(screen.queryByText("Tax.pdf")).toBeNull();
    expect(screen.getByText("The index is locked")).toBeTruthy();
  });

  it("keeps what is listed when it was only a refresh", async () => {
    const view = render(list("tax", async () => page([row(1, "Tax.pdf")])));
    await settle();
    view.rerender(list("tax", async () => Promise.reject("no"), { revision: 1 }));
    await settle();
    expect(screen.getByText("Tax.pdf")).toBeTruthy();
  });
});

it("asks only for the pages on screen", async () => {
  const fetcher = vi.fn(async () => page(Array.from({ length: 50 }, (_, i) => row(i + 1)), 5000));
  render(list("all", fetcher));
  await settle();
  expect(fetcher.mock.calls).toEqual([[0, 50]]);
});

it("highlights matches whatever their accents", async () => {
  render(list("resume", async () => page([row(1, "Résumé.pdf")]), { highlight: ["resume"] }));
  await settle();
  expect(screen.getByText("Résumé").tagName).toBe("MARK");
});
