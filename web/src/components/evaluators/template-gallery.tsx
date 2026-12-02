import { Link } from "@tanstack/react-router";
import { ChevronDown, ChevronRight } from "lucide-react";
import { useState } from "react";
import { $api } from "@/api/client";
import { evaluatorTemplatesInit } from "@/api/queries-evaluation";
import type { Schema } from "@/api/types";
import { Button } from "@/components/ui/button";
import { Skeleton } from "@/components/ui/skeleton";
import { useBackState } from "@/lib/list-return";

type Template = Schema<"EvaluatorTemplate">;

/** The output type a template's judge produces: `numeric`, `boolean` or `categorical`. */
function outputTypeOf(template: Template): string {
  const type: unknown = template.output.type;
  return typeof type === "string" ? type : "—";
}

/** "Start from a template": one card per template, each opening the new-evaluator form with it. */
export function TemplateGallery({
  org,
  project,
  defaultCollapsed = false,
}: {
  org: string;
  project: string;
  defaultCollapsed?: boolean;
}) {
  const [override, setOverride] = useState<boolean | undefined>(undefined);
  const open = override ?? !defaultCollapsed;
  // The new evaluator page's back link returns to the list the gallery is on.
  const backState = useBackState("Evaluators");
  const templates = $api.useQuery(
    "get",
    "/api/v1/projects/{project}/evaluator-templates",
    evaluatorTemplatesInit(org, project),
  );

  if (templates.isPending) {
    return <Skeleton className="h-20 w-full" />;
  }
  const list = templates.data?.data ?? [];
  if (templates.isError || list.length === 0) {
    return null;
  }

  return (
    <section aria-labelledby="template-gallery-heading" className="flex flex-col gap-3">
      <div className="flex items-center gap-2">
        <h2 id="template-gallery-heading" className="text-body font-medium">
          Start from a template
        </h2>
        <Button
          type="button"
          variant="ghost"
          size="xs"
          className="font-normal text-foreground/80 hover:text-foreground"
          aria-expanded={open}
          onClick={() => {
            setOverride(!open);
          }}
        >
          {open ? (
            <>
              <ChevronDown aria-hidden="true" className="size-3.5" />
              Hide templates
            </>
          ) : (
            <>
              <ChevronRight aria-hidden="true" className="size-3.5" />
              Show templates
            </>
          )}
        </Button>
      </div>
      {open ? (
        <div className="grid grid-cols-1 gap-3 sm:grid-cols-2 lg:grid-cols-3">
          {list.map((template) => (
            <Link
              key={template.id}
              to="/$org/$project/evaluators/new"
              params={{ org, project }}
              search={{ template: template.id }}
              state={backState}
              className="flex flex-col gap-1.5 rounded-lg border border-border/75 bg-card p-3.5 text-card-foreground card-elevated outline-none transition-colors hover:border-primary/35 hover:bg-row-hover focus-visible:outline-2 focus-visible:outline-ring focus-visible:outline-offset-2 focus-visible:outline-solid"
            >
              <span className="flex items-center justify-between gap-2">
                <span className="text-ui font-medium text-foreground">{template.name}</span>
                <span className="rounded-full border border-border/75 bg-foreground/[0.04] px-2 py-0.5 leading-none font-mono text-caption text-muted-foreground">
                  {outputTypeOf(template)}
                </span>
              </span>
              <span className="line-clamp-1 text-body text-muted-foreground">
                {template.description}
              </span>
            </Link>
          ))}
        </div>
      ) : null}
    </section>
  );
}
