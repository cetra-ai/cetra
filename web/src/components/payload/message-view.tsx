import {
  Bot,
  ChevronDown,
  ChevronRight,
  MessageSquare,
  Settings2,
  User,
  Wrench,
} from "lucide-react";
import { type ReactNode, useState } from "react";
import type { Schema } from "@/api/types";
import { PartView } from "@/components/payload/part-view";
import { ShowMore } from "@/components/payload/show-more";
import { Badge } from "@/components/ui/badge";
import { cn } from "@/lib/cn";
import type { ToolLinks } from "@/lib/tool-calls";

/**
 * One chat message: either a compact card (`card`, used in span detail) or a borderless
 * left-accented thread item (`thread`, used in Transcript, with collapsible `system` chips).
 */
export function MessageView({
  message,
  projectRef,
  links,
  variant = "card",
}: {
  message: Schema<"Message">;
  projectRef?: string;
  links: ToolLinks;
  variant?: "card" | "thread";
}) {
  const role = message.role.length > 0 ? message.role : "other";
  const Icon = roleIcon(role);
  if (variant === "thread") {
    if (role === "system") {
      return (
        <CollapsibleSystemMessage
          message={message}
          role={role}
          projectRef={projectRef}
          links={links}
        />
      );
    }
    return (
      <article
        className={cn("flex min-w-0 flex-col gap-1 border-l-2 py-0.5 pl-3", roleBorder(role))}
      >
        <header className="flex flex-wrap items-center gap-1.5 text-caption">
          <span className={cn("font-semibold tracking-wider uppercase", roleText(role))}>
            {capitalise(role)}
          </span>
          {message.name ? <span className="text-muted-foreground">{message.name}</span> : null}
          {message.finish_reason ? (
            <Badge variant="outline" className="text-caption text-muted-foreground">
              {message.finish_reason}
            </Badge>
          ) : null}
        </header>
        <ShowMore>
          <div className="flex flex-col gap-1">{partsOf(message, projectRef, links)}</div>
        </ShowMore>
      </article>
    );
  }
  return (
    <article
      className={cn("rounded-md border border-border/75 border-l-2 bg-card", roleBorder(role))}
    >
      <header className="flex flex-wrap items-center gap-1.5 px-3 pt-2 pb-1 text-caption">
        <Icon className="size-3.5 text-muted-foreground" aria-hidden />
        <span className="font-medium text-muted-foreground">{capitalise(role)}</span>
        {message.name ? <span className="text-muted-foreground/80">{message.name}</span> : null}
        {message.finish_reason ? (
          <Badge variant="outline" className="text-caption text-muted-foreground">
            {message.finish_reason}
          </Badge>
        ) : null}
      </header>
      <div className="px-3 pb-2.5">
        <ShowMore>
          <div className="flex flex-col gap-1">{partsOf(message, projectRef, links)}</div>
        </ShowMore>
      </div>
    </article>
  );
}

function CollapsibleSystemMessage({
  message,
  role,
  projectRef,
  links,
}: {
  message: Schema<"Message">;
  role: string;
  projectRef?: string;
  links: ToolLinks;
}) {
  const [open, setOpen] = useState(false);
  const preview = systemPreview(message);
  return (
    <article className="flex min-w-0 max-w-full flex-col items-start gap-1.5">
      <button
        type="button"
        aria-expanded={open}
        onClick={() => setOpen((current) => !current)}
        className="focus-ring inline-flex max-w-full items-center gap-1.5 rounded-md border border-border/60 bg-foreground/[0.04] px-2 py-1 text-left text-caption text-muted-foreground transition-colors hover:border-border hover:text-foreground"
      >
        {open ? (
          <ChevronDown className="size-3 shrink-0" aria-hidden />
        ) : (
          <ChevronRight className="size-3 shrink-0" aria-hidden />
        )}
        <Settings2 className="size-3 shrink-0" aria-hidden />
        <span className="shrink-0 font-medium">{capitalise(role)}</span>
        {!open && preview !== "" ? (
          <span className="min-w-0 truncate text-muted-foreground/80">{`· ${preview}`}</span>
        ) : null}
      </button>
      {open ? (
        <div className="w-full rounded-md border border-border/60 bg-surface/65 px-3 py-2">
          <ShowMore>
            <div className="flex flex-col gap-1">{partsOf(message, projectRef, links)}</div>
          </ShowMore>
        </div>
      ) : null}
    </article>
  );
}

function systemPreview(message: Schema<"Message">): string {
  for (const part of message.parts) {
    if (part.type === "text" && typeof part.content === "string") {
      const collapsed = part.content.replace(/\s+/g, " ").trim();
      if (collapsed.length > 0) return collapsed;
    }
  }
  return "";
}

function partsOf(
  message: Schema<"Message">,
  projectRef: string | undefined,
  links: ToolLinks,
): ReactNode[] {
  const seen = new Map<string, number>();
  return message.parts.map((part) => (
    <PartView key={partKey(part, seen)} part={part} projectRef={projectRef} links={links} />
  ));
}

function partKey(part: Schema<"Part">, seen: Map<string, number>): string {
  const id = "id" in part && typeof part.id === "string" ? part.id : "";
  const content =
    "content" in part && typeof part.content === "string" ? part.content.slice(0, 24) : "";
  const base = `${part.type ?? "part"}\0${id}\0${content}`;
  const n = seen.get(base) ?? 0;
  seen.set(base, n + 1);
  return `${base}\0${n}`;
}

function capitalise(text: string): string {
  return text.charAt(0).toUpperCase() + text.slice(1);
}

function roleIcon(role: string) {
  if (role === "user") return User;
  if (role === "assistant") return Bot;
  if (role === "system") return Settings2;
  if (role === "tool") return Wrench;
  return MessageSquare;
}

function roleBorder(role: string): string {
  if (role === "system") return "border-l-muted-foreground";
  if (role === "user") return "border-l-kind-span";
  if (role === "assistant") return "border-l-kind-llm";
  if (role === "tool") return "border-l-kind-tool";
  return "border-l-kind-agent";
}

function roleText(role: string): string {
  if (role === "user") return "text-kind-span";
  if (role === "assistant") return "text-kind-llm";
  if (role === "tool") return "text-kind-tool";
  return "text-muted-foreground";
}
