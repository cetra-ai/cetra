import { useQueryClient } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { Sparkles, ThumbsDown, ThumbsUp } from "lucide-react";
import { type ReactNode, type UIEvent, useEffect, useRef } from "react";
import { $api } from "@/api/client";
import { projectRef } from "@/api/project-ref";
import { conversationKey } from "@/api/queries-assistant";
import { AnswerMarkdown } from "@/components/assistant/answer-markdown";
import { chipValue } from "@/components/assistant/composer";
import { DraftCard } from "@/components/assistant/draft-card";
import { ToolStep } from "@/components/assistant/tool-step";
import { CopyButton } from "@/components/copy-button";
import { Button } from "@/components/ui/button";
import { fieldLabel, PAGE_LABEL } from "@/lib/assistant/starters";
import type { AssistantBubble, Bubble } from "@/lib/assistant/transcript";
import { PRESETS, presetLabel } from "@/lib/time-range";

const FEEDBACK_PATH =
  "/api/v1/projects/{project}/assistant/conversations/{id}/messages/{seq}/feedback";
/** Within this many pixels of the bottom, new content keeps the view at the bottom. */
const STICK_PX = 48;

type Rate = (seq: number, feedback: "up" | "down" | null) => void;

function contextEntries(
  context: Record<string, unknown> | undefined,
): [string, string | number | boolean][] {
  return Object.entries(context ?? {}).filter(
    (entry): entry is [string, string | number | boolean] =>
      typeof entry[1] === "string" || typeof entry[1] === "number" || typeof entry[1] === "boolean",
  );
}

/** The context of a question as one line: `on Traces · Last 7 days · Filter status = 'error'`. */
export function contextLine(context: Record<string, unknown> | undefined): string {
  return contextEntries(context)
    .map(([key, value]) => {
      if (key === "page" && typeof value === "string" && value in PAGE_LABEL) {
        return `on ${PAGE_LABEL[value as keyof typeof PAGE_LABEL]}`;
      }
      if (
        key === "range" &&
        typeof value === "string" &&
        (PRESETS as readonly string[]).includes(value)
      ) {
        return presetLabel(value as (typeof PRESETS)[number]);
      }
      return `${fieldLabel(key)} ${chipValue(value)}`;
    })
    .join(" · ");
}

function UserBubble({ text, context }: { text: string; context?: Record<string, unknown> }) {
  const line = contextLine(context);
  return (
    <div className="flex flex-col items-end gap-1.5">
      <div className="max-w-[85%] rounded-md bg-muted p-2.5 text-ui break-words whitespace-pre-wrap">
        {text}
      </div>
      {line !== "" ? (
        <p aria-label="Context of this question" className="text-caption text-muted-foreground/80">
          {line}
        </p>
      ) : null}
    </div>
  );
}

function AssistantBubbleView({
  org,
  project,
  bubble,
  rate,
  onAsk,
}: {
  org: string;
  project: string;
  bubble: AssistantBubble;
  rate: Rate;
  onAsk?: (question: string) => void;
}) {
  const feedbackSeq = bubble.feedbackSeq;
  // Text before a tool step or a draft narrates the work: it is muted, the answer is not.
  const lastWork = bubble.blocks.findLastIndex((block) => block.type !== "text");
  const answerText = bubble.blocks
    .flatMap((block, index) => (block.type === "text" && index > lastWork ? [block.text] : []))
    .join("\n\n");
  return (
    <div className="flex gap-2.5 text-ui">
      <span
        aria-hidden="true"
        className="mt-0.5 flex size-5 shrink-0 items-center justify-center rounded-md bg-primary/15 text-primary"
      >
        <Sparkles className="size-3" />
      </span>
      <div className="flex min-w-0 flex-1 flex-col gap-2">
        {bubble.blocks.map((block, index) => {
          if (block.type === "text") {
            if (index < lastWork) {
              return (
                <div
                  // biome-ignore lint/suspicious/noArrayIndexKey: blocks only append, so a text block keeps its index
                  key={`text-${index}`}
                  data-narration="true"
                  className="[&_p]:text-muted-foreground"
                >
                  <AnswerMarkdown text={block.text} onAsk={onAsk} />
                </div>
              );
            }
            // biome-ignore lint/suspicious/noArrayIndexKey: blocks only append, so a text block keeps its index
            return <AnswerMarkdown key={`text-${index}`} text={block.text} onAsk={onAsk} />;
          }
          if (block.type === "step") {
            return <ToolStep key={`step-${block.step.id}`} step={block.step} />;
          }
          return <DraftCard key={`draft-${block.id}`} kind={block.kind} draft={block.draft} />;
        })}
        {bubble.status === "streaming" && bubble.blocks.length === 0 ? (
          <p className="text-muted-foreground">Thinking…</p>
        ) : null}
        {bubble.status === "cancelled" ? (
          <p className="text-caption text-muted-foreground">Stopped</p>
        ) : null}
        {bubble.status === "failed" ? (
          <p className="text-caption text-destructive">This answer failed.</p>
        ) : null}
        {(bubble.status === "complete" && feedbackSeq !== undefined) ||
        bubble.traceId !== undefined ? (
          <div className="flex items-center gap-1 text-muted-foreground">
            {bubble.status === "complete" && feedbackSeq !== undefined ? (
              <>
                <Button
                  type="button"
                  variant="ghost"
                  size="icon-sm"
                  aria-label="Thumbs up"
                  aria-pressed={bubble.feedback === "up"}
                  onClick={() => {
                    rate(feedbackSeq, bubble.feedback === "up" ? null : "up");
                  }}
                >
                  <ThumbsUp />
                </Button>
                <Button
                  type="button"
                  variant="ghost"
                  size="icon-sm"
                  aria-label="Thumbs down"
                  aria-pressed={bubble.feedback === "down"}
                  onClick={() => {
                    rate(feedbackSeq, bubble.feedback === "down" ? null : "down");
                  }}
                >
                  <ThumbsDown />
                </Button>
                {answerText !== "" ? <CopyButton value={answerText} label="answer" /> : null}
              </>
            ) : null}
            {bubble.traceId !== undefined ? (
              <Link
                to="/$org/$project/traces/$traceId"
                params={{ org, project, traceId: bubble.traceId }}
                className="ml-1 w-fit text-caption text-muted-foreground underline-offset-2 hover:text-foreground hover:underline"
              >
                View trace
              </Link>
            ) : null}
          </div>
        ) : null}
      </div>
    </div>
  );
}

/**
 * The bubbles of one conversation. It scrolls to the bottom on new content, unless the reader has
 * scrolled up. Thumbs rate a complete answer (`PUT …/messages/{seq}/feedback`).
 */
export function Transcript({
  org,
  project,
  conversationId,
  bubbles,
  empty,
  onAsk,
}: {
  org: string;
  project: string;
  conversationId: string;
  bubbles: Bubble[];
  /** Shown while the chat has no messages. */
  empty: ReactNode;
  /** Sends an answer's `ask:` follow-up question; undefined while one cannot be sent. */
  onAsk?: (question: string) => void;
}) {
  const ref = projectRef(org, project);
  const queryClient = useQueryClient();
  const feedback = $api.useMutation("put", FEEDBACK_PATH, { gcTime: 0 });
  const scroller = useRef<HTMLDivElement>(null);
  const stick = useRef(true);

  // Another chat starts at its newest content, even when the reader had scrolled up in the last one.
  // biome-ignore lint/correctness/useExhaustiveDependencies: the chat switch is the trigger
  useEffect(() => {
    stick.current = true;
  }, [conversationId]);

  // biome-ignore lint/correctness/useExhaustiveDependencies: new content is the trigger to scroll
  useEffect(() => {
    const element = scroller.current;
    if (element !== null && stick.current) {
      element.scrollTop = element.scrollHeight;
    }
  }, [bubbles]);

  const rate: Rate = (seq, value) => {
    feedback.mutate(
      { params: { path: { project: ref, id: conversationId, seq } }, body: { feedback: value } },
      {
        onSuccess: () => {
          void queryClient.invalidateQueries({
            queryKey: conversationKey(org, project, conversationId),
          });
        },
      },
    );
  };

  function onScroll(event: UIEvent<HTMLDivElement>) {
    const element = event.currentTarget;
    stick.current = element.scrollHeight - element.scrollTop - element.clientHeight < STICK_PX;
  }

  return (
    <div
      ref={scroller}
      onScroll={onScroll}
      className="flex min-h-0 flex-1 flex-col gap-4 overflow-y-auto p-3"
    >
      {bubbles.length === 0 ? (
        <div className="m-auto w-full">{empty}</div>
      ) : (
        bubbles.map((bubble, index) =>
          bubble.role === "user" ? (
            // biome-ignore lint/suspicious/noArrayIndexKey: bubbles only append; a refetch rebuilds the list
            <UserBubble key={index} text={bubble.text} context={bubble.context} />
          ) : (
            <AssistantBubbleView
              // biome-ignore lint/suspicious/noArrayIndexKey: bubbles only append; a refetch rebuilds the list
              key={index}
              org={org}
              project={project}
              bubble={bubble}
              rate={rate}
              onAsk={onAsk}
            />
          ),
        )
      )}
    </div>
  );
}
