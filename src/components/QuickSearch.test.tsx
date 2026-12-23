import { mockIPC, mockWindows } from "@tauri-apps/api/mocks";
import { act, fireEvent, render, screen } from "@testing-library/react";
import { beforeEach, expect, it } from "vitest";
import type { Page } from "../lib/api";
import { later, page, row } from "../test/helpers";
import { QuickSearch } from "./QuickSearch";

let opened: number[];
let answers: Record<string, ReturnType<typeof later<Page>>>;

beforeEach(async () => {
  opened = [];
  answers = { tax: later(), taxi: later() };
  mockWindows("quick");
  mockIPC(
    (command, args) => {
      if (command === "open_file") opened.push((args as { id: number }).id);
      if (command === "list_files") return page([row(1)]);
      if (command === "search_files") return answers[(args as { query: { text: string } }).query.text].promise;
    },
    { shouldMockEvents: true },
  );
  render(<QuickSearch />);
  await act(async () => {});
});

const input = () => screen.getByRole("textbox") as HTMLInputElement;
const type = (value: string) => act(async () => void fireEvent.change(input(), { target: { value } }));
const press = (key: string) => act(async () => void fireEvent.keyDown(input(), { key }));

it("opens the best match for what was typed, once, however fast Enter came", async () => {
  await type("tax");
  await press("Enter");
  await press("Enter");
  expect(opened).toEqual([]);
  await answers.tax.resolve(page([row(7), row(8)]));
  expect(opened).toEqual([7]);
});

it("opens nothing after Escape", async () => {
  await type("tax");
  await press("Enter");
  await press("Escape");
  await answers.tax.resolve(page([row(7)]));
  expect(opened).toEqual([]);
});

it("ignores an answer that comes too late", async () => {
  await type("tax");
  await act(async () => new Promise((done) => setTimeout(done, 80)));
  await type("taxi");
  await act(async () => new Promise((done) => setTimeout(done, 80)));
  await answers.taxi.resolve(page([row(8, "Taxi.pdf")]));
  await answers.tax.resolve(page([row(7, "Tax.pdf")]));
  expect(screen.queryByText("Tax.pdf")).toBeNull();
  await press("Enter");
  expect(opened).toEqual([8]);
});
