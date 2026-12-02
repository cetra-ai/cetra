import type { LucideIcon } from "lucide-react";
import type { ComponentProps, ReactNode } from "react";
import { cn } from "@/lib/cn";

/** An icon and a value. `label` is read by screen readers and not shown. Spreads its props, so it can be a `TooltipTrigger asChild` child. */
export function MetricChip({
  icon: Icon,
  label,
  children,
  className,
  ...props
}: ComponentProps<"span"> & {
  icon: LucideIcon;
  label: string;
  children: ReactNode;
}) {
  return (
    <span
      {...props}
      className={`text-caption ${cn("inline-flex items-center gap-1 text-muted-foreground", className)}`}
    >
      <Icon aria-hidden="true" className="size-3 text-muted-foreground/75" />
      <span className="sr-only">{label}</span>
      <span className="num text-foreground/85">{children}</span>
    </span>
  );
}
