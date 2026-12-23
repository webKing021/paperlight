import { act } from "@testing-library/react";
import type { FileRow, Page } from "../lib/api";

export function row(id: number, name = `Document ${id}.pdf`): FileRow {
  return {
    id,
    name,
    path: `D:\\Work\\${name}`,
    ext: "pdf",
    kind: "pdf",
    dir: "D:\\Work",
    size: 1000,
    createdAt: null,
    modifiedAt: 1,
    isFavourite: false,
    openCount: 0,
    lastOpenedAt: null,
    tags: [],
  } as FileRow;
}

export const page = (items: FileRow[], total = items.length): Page => ({ total, capped: false, offset: 0, items });

/** A promise that is settled by hand, to decide in which order answers arrive. */
export function later<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<T>((res, rej) => ([resolve, reject] = [res, rej]));
  return {
    promise,
    resolve: (value: T) => act(async () => resolve(value)),
    reject: (reason: unknown) => act(async () => reject(reason)),
  };
}
