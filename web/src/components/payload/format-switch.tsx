import { useEffect, useState } from "react";
import { isEmbedMode } from "@/lib/embed";
import { STORAGE_PREFIX } from "@/product";

export const PAYLOAD_FORMAT_KEY = `${STORAGE_PREFIX}payload-format`;

export type PayloadMode = "pretty" | "json" | "raw";

const MODES: { mode: PayloadMode; label: string }[] = [
  { mode: "pretty", label: "Pretty" },
  { mode: "json", label: "JSON" },
  { mode: "raw", label: "Raw" },
];

const listeners = new Set<() => void>();
let memoryMode: PayloadMode = "pretty";

export function readPayloadMode(): PayloadMode {
  if (isEmbedMode()) {
    return memoryMode;
  }
  try {
    const stored = localStorage.getItem(PAYLOAD_FORMAT_KEY);
    if (stored === "pretty" || stored === "json" || stored === "raw") {
      return stored;
    }
    return "pretty";
  } catch {
    return memoryMode;
  }
}

/** The Pretty / JSON / Raw choice, shared by every payload on the page and remembered per user. */
export function usePayloadFormat(): [PayloadMode, (mode: PayloadMode) => void] {
  const [mode, setMode] = useState(readPayloadMode);
  useEffect(() => {
    const listener = () => {
      setMode(readPayloadMode());
    };
    listeners.add(listener);
    return () => {
      listeners.delete(listener);
    };
  }, []);
  const update = (next: PayloadMode) => {
    memoryMode = next;
    if (!isEmbedMode()) {
      try {
        localStorage.setItem(PAYLOAD_FORMAT_KEY, next);
      } catch {
        // Blocked storage: keep the in-memory choice for this page.
      }
    }
    setMode(next);
    for (const listener of listeners) {
      listener();
    }
  };
  return [mode, update];
}

export function FormatSwitch({
  value,
  onChange,
}: {
  value: PayloadMode;
  onChange: (mode: PayloadMode) => void;
}) {
  return (
    <fieldset className="inline-flex items-center rounded-md border border-border/70 bg-foreground/[0.04] p-0.5">
      <legend className="sr-only">Payload format</legend>
      {MODES.map((item) => (
        <button
          key={item.mode}
          type="button"
          aria-pressed={value === item.mode}
          className="h-5 rounded-[4px] px-2 text-caption font-normal text-muted-foreground transition-colors hover:text-foreground aria-pressed:bg-muted aria-pressed:font-medium aria-pressed:text-foreground"
          onClick={() => onChange(item.mode)}
        >
          {item.label}
        </button>
      ))}
    </fieldset>
  );
}
