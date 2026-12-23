import clsx from "clsx";
import { X } from "lucide-react";
import { type ReactNode } from "react";

export type Change = (fn: () => Promise<unknown>, rescan?: boolean) => Promise<boolean>;

export function Section({
  title,
  description,
  action,
  children,
}: {
  title: string;
  description?: string;
  action?: ReactNode;
  children: ReactNode;
}) {
  return (
    <section className="mt-9">
      <div className="mb-2.5 flex items-end justify-between gap-4">
        <div>
          <h2 className="text-[14px] font-semibold text-ink">{title}</h2>
          {description && <p className="mt-0.5 text-[12.5px] leading-relaxed text-graphite">{description}</p>}
        </div>
        {action}
      </div>
      {children}
    </section>
  );
}

/** A Windows-Settings-like group of rows. */
export function Card({ children, className }: { children: ReactNode; className?: string }) {
  return (
    <div className={clsx("divide-y divide-line overflow-hidden rounded-lg border border-line bg-sheet", className)}>
      {children}
    </div>
  );
}

export function Row({
  title,
  hint,
  icon,
  children,
  className,
}: {
  title: ReactNode;
  hint?: ReactNode;
  icon?: ReactNode;
  children?: ReactNode;
  className?: string;
}) {
  return (
    <div className={clsx("group flex min-h-[56px] items-center gap-3.5 px-4 py-2.5", className)}>
      {icon}
      <div className="min-w-0 flex-1">
        <div className="truncate text-[13px] text-ink">{title}</div>
        {hint && <div className="text-[12px] leading-snug text-pencil">{hint}</div>}
      </div>
      {children}
    </div>
  );
}

export function Note({ children }: { children: ReactNode }) {
  return <p className="mt-2 px-1 text-[12px] leading-relaxed text-pencil">{children}</p>;
}

export const BUTTON = "flex h-8 shrink-0 items-center gap-1.5 rounded-md px-3 text-[12.5px] font-medium disabled:opacity-40";

export function Button({
  onClick,
  disabled,
  tone = "secondary",
  children,
}: {
  onClick: () => void;
  disabled?: boolean;
  tone?: "primary" | "secondary" | "danger";
  children: ReactNode;
}) {
  return (
    <button
      type="button"
      onClick={onClick}
      disabled={disabled}
      className={clsx(
        BUTTON,
        tone === "primary" && "bg-ink text-on-ink hover:opacity-90",
        tone === "danger" && "bg-danger text-white hover:opacity-90",
        tone === "secondary" && "border border-line-strong bg-sheet text-ink hover:bg-hover",
      )}
    >
      {children}
    </button>
  );
}

export function IconBox({ children }: { children: ReactNode }) {
  return (
    <span className="flex size-8 shrink-0 items-center justify-center rounded-md bg-paper-2 text-graphite">
      {children}
    </span>
  );
}

export function RemoveButton({ title, onClick }: { title: string; onClick: () => void }) {
  return (
    <button
      type="button"
      title={title}
      onClick={onClick}
      className="flex size-7 items-center justify-center rounded-md text-pencil opacity-0 hover:bg-hover hover:text-ink focus-visible:opacity-100 group-hover:opacity-100"
    >
      <X className="size-4" />
    </button>
  );
}
