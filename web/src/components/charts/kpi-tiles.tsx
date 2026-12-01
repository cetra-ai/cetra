import { cn } from "cn";
import { ArrowDown, ArrowUp, Minus } from "lucide-react";
import { Fragment, useId } from "react";
import type { KpiDelta, KpiDirection } from "@/lib/metrics";

/**
 * What a rise in a metric means. `up-good`: a rise is good news. `up-bad`: a
 * rise is bad news. `neutral`: the delta is shown in the muted colour.
 */
export type KpiTone = "up-good" | "up-bad" | "neutral";

/** A change of at least this many percent shows as a ratio (`×6`) instead. */
const RATIO_FROM_PCT = 500;
const SPARK_HEIGHT = 20;
export function Delta({ tone, delta }: { tone: KpiTone; delta: KpiDelta }) {
  const Icon = delta.direction === "up" ? ArrowUp : delta.direction === "down" ? ArrowDown : Minus;
  return (
    <span
      className={cn(
        "inline-flex items-center gap-0.5",
        deltaClass(tone, delta.isNew ? "up" : delta.direction),
      )}
    >
      {delta.isNew ? null : <Icon aria-hidden className="size-3" />}
      {deltaText(delta)}
    </span>
  );
}

/** The badge text: `new`, a ratio for large changes, otherwise the percentage. `null` shows no text. */
function deltaText(delta: KpiDelta): string | null {
  if (delta.isNew) {
    return "new";
  }
  if (delta.changePct === undefined) {
    return null;
  }
  if (Math.abs(delta.changePct) >= RATIO_FROM_PCT && delta.value !== undefined && delta.previous) {
    return `×${formatChange(delta.value / delta.previous)}`;
  }
  return `${formatChange(delta.changePct)}%`;
}

function deltaClass(tone: KpiTone, direction: KpiDirection): string {
  if (tone === "neutral" || direction === "flat") {
    return "rounded-full bg-muted px-1.5 py-0.5 font-mono text-caption text-muted-foreground";
  }
  const good = tone === "up-good" ? direction === "up" : direction === "down";
  return good
    ? "rounded-full border px-1.5 py-0.5 font-mono text-caption font-medium tone-good"
    : "rounded-full border px-1.5 py-0.5 font-mono text-caption font-medium tone-bad";
}

function formatChange(changePct: number): string {
  const abs = Math.abs(changePct);
  const rounded = abs >= 10 ? Math.round(abs) : Math.round(abs * 10) / 10;
  return Number.isInteger(rounded) ? String(rounded) : rounded.toFixed(1);
}

/**
 * A small line under the value. Gaps break the line. Nothing is drawn with
 * fewer than two present values.
 */
export function Sparkline({
  values,
  color = "var(--chart-1)",
}: {
  values?: readonly (number | null)[];
  color?: string;
}) {
  const gradId = useId();
  if (!values) {
    return null;
  }
  const present = values.filter(isNumber);
  if (present.length < 2) {
    return null;
  }
  const min = Math.min(...present);
  const span = Math.max(...present) - min;
  const last = values.length - 1;
  const runs: { x: string; point: string }[][] = [];
  let run: { x: string; point: string }[] = [];
  values.forEach((value, index) => {
    if (!isNumber(value)) {
      runs.push(run);
      run = [];
      return;
    }
    const x = last === 0 ? 0 : (index / last) * 100;
    const y =
      span === 0
        ? SPARK_HEIGHT / 2
        : SPARK_HEIGHT - 2 - ((value - min) / span) * (SPARK_HEIGHT - 4);
    const xText = x.toFixed(2);
    run.push({ x: xText, point: `${xText},${y.toFixed(2)}` });
  });
  runs.push(run);
  return (
    <svg
      aria-hidden="true"
      className="mt-1 block h-5 w-full"
      viewBox={`0 0 100 ${SPARK_HEIGHT}`}
      preserveAspectRatio="none"
    >
      <defs>
        <linearGradient id={gradId} x1="0" y1="0" x2="0" y2="1">
          <stop offset="0%" stopColor={color} stopOpacity={0.26} />
          <stop offset="100%" stopColor={color} stopOpacity={0} />
        </linearGradient>
      </defs>
      {runs
        .filter((entries) => entries.length >= 2)
        .map((entries) => {
          const points = entries.map((entry) => entry.point);
          const firstX = entries[0]?.x ?? "0";
          const lastX = entries.at(-1)?.x ?? "0";
          return (
            <Fragment key={entries[0]?.point}>
              <polygon
                fill={`url(#${gradId})`}
                points={`${firstX},${SPARK_HEIGHT} ${points.join(" ")} ${lastX},${SPARK_HEIGHT}`}
              />
              <polyline
                points={points.join(" ")}
                fill="none"
                stroke={color}
                strokeWidth={1.75}
                strokeLinecap="round"
                strokeLinejoin="round"
                vectorEffect="non-scaling-stroke"
              />
            </Fragment>
          );
        })}
    </svg>
  );
}

function isNumber(value: number | null | undefined): value is number {
  return typeof value === "number" && Number.isFinite(value);
}
