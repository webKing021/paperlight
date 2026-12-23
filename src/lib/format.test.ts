import { describe, expect, it } from "vitest";
import { formatRelative, formatSize, plural } from "./format";

describe("formatSize", () => {
  it.each([
    [0, "0 B"],
    [1023, "1023 B"],
    [1024, "1.0 KB"],
    [1024 * 9.96, "10 KB"],
    [1024 * 1023.4, "1023 KB"],
    [1024 * 1023.7, "1.0 MB"],
    [1024 ** 3 * 2.5, "2.5 GB"],
  ])("%d is %s", (bytes, text) => expect(formatSize(bytes)).toBe(text));
});

describe("formatRelative", () => {
  const now = new Date(2026, 11, 23, 9, 0).getTime();
  const at = (...date: [number, number, number, number, number]) => formatRelative(new Date(...date).getTime(), now);

  it("never rounds up", () => {
    expect(at(2026, 11, 23, 8, 59)).toBe("1 minute ago");
    expect(at(2026, 11, 23, 7, 1)).toBe("1 hour ago");
  });
  it("counts days by the calendar", () => {
    expect(at(2026, 11, 22, 8, 0)).toBe("yesterday");
    expect(at(2026, 11, 21, 23, 0)).toBe("2 days ago");
  });
  it("has something to say without a date", () => expect(formatRelative(null)).toBe("—"));
});

it("plural", () => {
  expect([plural(0, "set"), plural(1, "set"), plural(2, "set")]).toEqual(["0 sets", "1 set", "2 sets"]);
});
