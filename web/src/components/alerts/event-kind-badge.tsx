import type { Schema } from "@/api/types";
import { StatusPill } from "@/components/settings/status-pill";

/** The kind of an alert event: "Fired", "Resolved", "No data" or "Reminder". */
export function EventKindBadge({ kind }: { kind: Schema<"AlertEventKind"> }) {
  switch (kind) {
    case "fired":
      return <StatusPill tone="error">Fired</StatusPill>;
    case "resolved":
      return <StatusPill tone="ok">Resolved</StatusPill>;
    case "no_data":
      return <StatusPill tone="unset">No data</StatusPill>;
    case "reminder":
      return <StatusPill tone="warn">Reminder</StatusPill>;
  }
}
