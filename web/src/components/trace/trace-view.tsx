import { Link } from "@tanstack/react-router";
import { AddToQueueButton } from "@/components/annotation-queues/add-to-queue-dialog";
import { AddToDatasetButton } from "@/components/datasets/add-to-dataset-dialog";
import { useProject } from "@/components/shell/project-context";
import { RunEvaluatorButton } from "@/components/trace/run-evaluator-dialog";
import {
  TraceViewCore,
  type TraceViewProps,
  traceIsRecent,
} from "@/components/trace/trace-view-core";
import { Button } from "@/components/ui/button";

export { traceIsRecent };

export function TraceView(props: TraceViewProps) {
  const { org, project } = useProject();
  return (
    <TraceViewCore
      {...props}
      renderActions={({ trace, selected, selectedRow, rootSpanId, selectedIsRoot }) => (
        <>
          <RunEvaluatorButton
            trace={trace}
            spanId={selectedRow ? selected : undefined}
            selectedIsRoot={selectedIsRoot}
          />
          <AddToDatasetButton
            traceId={trace.trace_id}
            rootSpanId={rootSpanId}
            spanId={selectedRow ? selected : undefined}
            selectedIsRoot={selectedIsRoot}
          />
          {selectedRow?.span.span_kind === "llm" ? (
            <Button asChild variant="outline" size="sm">
              <Link
                to="/$org/$project/playground"
                params={{ org, project }}
                search={{ trace: trace.trace_id, span: selectedRow.span.span_id }}
              >
                Open in playground
              </Link>
            </Button>
          ) : null}
          {selectedRow !== undefined && !selectedIsRoot ? (
            <AddToQueueButton
              target="span"
              items={[{ trace_id: trace.trace_id, span_id: selectedRow.span.span_id }]}
            />
          ) : (
            <AddToQueueButton target="trace" items={[{ trace_id: trace.trace_id }]} />
          )}
        </>
      )}
    />
  );
}
