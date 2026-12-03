import { useQuery } from "@tanstack/react-query";
import { useId, useState } from "react";
import { problemOf } from "@/api/problem";
import { traceDetailQuery } from "@/api/queries";
import { AnnotationForm } from "@/components/annotation/annotation-form";
import { useProject } from "@/components/shell/project-context";
import { Label } from "@/components/ui/label";
import { RadioGroup, RadioGroupItem } from "@/components/ui/radio-group";
import { Skeleton } from "@/components/ui/skeleton";
import { type AnnotationTarget, targetKey } from "@/lib/annotation";

/** The Annotate tab of a span: the form for the trace or for the span, switched by a radio pair. */
export function AnnotateTab({ traceId, spanId }: { traceId: string; spanId: string }) {
  const { org, project } = useProject();
  const trace = useQuery(traceDetailQuery(org, project, traceId));
  const [kind, setKind] = useState<"trace" | "span">("trace");
  const id = useId();

  if (trace.isPending) {
    return (
      <div className="flex flex-col gap-2">
        <Skeleton className="h-4 w-2/3" />
        <Skeleton className="h-4 w-full" />
      </div>
    );
  }
  if (trace.isError) {
    return (
      <p className="text-body">{problemOf(trace.error)?.title ?? "Could not load this trace"}</p>
    );
  }

  // The form copies the trace's session and user onto each score (D-I-18, D-I-37).
  const target: AnnotationTarget =
    kind === "trace" ? { type: "trace", traceId } : { type: "span", traceId, spanId };
  return (
    <div className="flex flex-col gap-3">
      <div className="flex items-center gap-2.5">
        <span className="text-caption text-muted-foreground">Target</span>
        <RadioGroup
          aria-label="Annotate"
          value={kind}
          onValueChange={(value) => {
            setKind(value === "span" ? "span" : "trace");
          }}
          className="inline-flex w-fit items-center gap-1 rounded-md border border-border/70 bg-foreground/[0.04] p-0.5"
        >
          <div className="flex items-center gap-1.5 rounded-[4px] px-2.5 py-1 text-muted-foreground transition-colors has-[[data-state=checked]]:bg-muted has-[[data-state=checked]]:text-foreground">
            <RadioGroupItem value="trace" id={`${id}-trace`} className="size-3.5" />
            <Label htmlFor={`${id}-trace`} className="cursor-pointer text-caption font-medium">
              Trace
            </Label>
          </div>
          <div className="flex items-center gap-1.5 rounded-[4px] px-2.5 py-1 text-muted-foreground transition-colors has-[[data-state=checked]]:bg-muted has-[[data-state=checked]]:text-foreground">
            <RadioGroupItem value="span" id={`${id}-span`} className="size-3.5" />
            <Label htmlFor={`${id}-span`} className="cursor-pointer text-caption font-medium">
              Span
            </Label>
          </div>
        </RadioGroup>
      </div>
      <AnnotationForm
        key={targetKey(target)}
        target={target}
        context={{
          sessionId: trace.data.trace.session_id,
          userId: trace.data.trace.user_id,
        }}
      />
    </div>
  );
}
