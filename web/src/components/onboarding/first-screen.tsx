import { Link } from "@tanstack/react-router";
import { Bot, Check } from "lucide-react";
import { useEffect, useState } from "react";
import { CopyButton } from "@/components/copy-button";
import { firstScreenPrompt, initCommand } from "@/components/onboarding/agent-prompt";
import { KeyInPlace, SecretKeyField } from "@/components/onboarding/key-in-place";
import {
  type Naming,
  ProjectName,
  SLUG_HINT_COMMAND,
  SLUG_HINT_KEY,
} from "@/components/onboarding/project-name";
import { SnippetTabs } from "@/components/onboarding/snippet-tabs";
import { PLACEHOLDER_KEY } from "@/components/onboarding/snippets";
import { Button } from "@/components/ui/button";
import type { FirstRunPath } from "@/lib/analytics";
import { DEMO_ORG_SLUG, DEMO_PROJECT_SLUG } from "@/lib/demo-org";

const MIGRATION_LINKS = [
  { label: "Langfuse", href: "https://cetra.sh/docs/integrations/from-langfuse/" },
  { label: "LangSmith", href: "https://cetra.sh/docs/integrations/from-langsmith/" },
  { label: "Phoenix", href: "https://cetra.sh/docs/integrations/from-phoenix/" },
  { label: "Laminar", href: "https://cetra.sh/docs/integrations/from-laminar/" },
  { label: "Opik", href: "https://cetra.sh/docs/integrations/from-opik/" },
  { label: "Helicone", href: "https://cetra.sh/docs/integrations/from-helicone/" },
  { label: "Braintrust", href: "https://cetra.sh/docs/integrations/from-braintrust/" },
] as const;

/** D-FR-3's first screen: Connect your app, and Explore the Demo org when `demo` is true. */
export function FirstScreen({
  origin,
  org,
  project,
  projectName,
  canConnect,
  demo,
  secret,
  createdKey,
  onKeyCreated,
  naming,
  onPathChosen,
}: {
  origin: string;
  org: string;
  project: string;
  projectName: string;
  /** Project admin or above: may approve `init` and create keys. */
  canConnect: boolean;
  /** `demoOrgEnabled()`; a prop so tests can show the column. */
  demo: boolean;
  /** The setup screen's new key: leads the column, fills the snippets, and replaces the key area. */
  secret?: string;
  /** A key created by the key area, held by the caller so it outlives this component. */
  createdKey?: string;
  /** Called with the secret when the key area creates a key. Omitted with `secret`. */
  onKeyCreated?: (secret: string) => void;
  /** Project admins on the traces page. Needs the project context. */
  naming?: Naming;
  /** Called when the user takes a path (D-FR-5). Only the traces page passes it. */
  onPathChosen?: (path: FirstRunPath) => void;
}) {
  return (
    <div className={demo ? "grid gap-8 md:grid-cols-2" : "grid gap-8"}>
      <ConnectColumn
        origin={origin}
        org={org}
        project={project}
        projectName={projectName}
        canConnect={canConnect}
        secret={secret}
        createdKey={createdKey}
        onKeyCreated={onKeyCreated}
        naming={naming}
        onPathChosen={onPathChosen}
      />
      {demo ? <DemoColumn onPathChosen={onPathChosen} /> : null}
    </div>
  );
}

function ConnectColumn({
  origin,
  org,
  project,
  projectName,
  canConnect,
  secret,
  createdKey,
  onKeyCreated,
  naming,
  onPathChosen,
}: {
  origin: string;
  org: string;
  project: string;
  projectName: string;
  canConnect: boolean;
  secret?: string;
  createdKey?: string;
  onKeyCreated?: (secret: string) => void;
  naming?: Naming;
  onPathChosen?: (path: FirstRunPath) => void;
}) {
  return (
    <section aria-labelledby="first-screen-connect" className="flex min-w-0 flex-col gap-4">
      <h2 id="first-screen-connect" className="text-body font-medium">
        Connect your app
      </h2>
      {naming === undefined ? (
        <p className="text-body text-muted-foreground">
          Project: <span className="font-medium text-foreground">{projectName}</span>
        </p>
      ) : (
        <ProjectName naming={naming} />
      )}
      {secret !== undefined ? <SecretKeyField secret={secret} /> : null}
      {canConnect ? (
        <>
          <p className="text-body">
            Run this in your app's directory. It signs you in, creates a key and writes it to .env.
          </p>
          <div className="relative rounded-md border bg-muted/40">
            <div className="absolute top-2 right-2">
              <CopyButton
                value={initCommand(origin, org, project)}
                label="init command"
                onCopied={() => onPathChosen?.("cli")}
              />
            </div>
            <pre className="overflow-auto p-3 pr-10 font-mono text-caption whitespace-pre">
              {initCommand(origin, org, project)}
            </pre>
          </div>
          <PromptButton
            value={firstScreenPrompt(origin, org, project)}
            onCopied={() => onPathChosen?.("agent_prompt")}
          />
          <p className="text-caption text-muted-foreground">
            The agent runs the command, you approve it in your browser, and it adds tracing to your
            app.
          </p>
          {naming?.form ? (
            <p className="text-caption text-muted-foreground">{SLUG_HINT_COMMAND}</p>
          ) : null}
        </>
      ) : (
        <p className="text-body">Ask a project admin to connect the app.</p>
      )}
      <div className="flex flex-wrap items-center gap-x-1.5 gap-y-1 text-body">
        <span className="text-muted-foreground">Switching from:</span>
        {MIGRATION_LINKS.map((link, index) => (
          <span key={link.href} className="inline-flex items-center gap-1.5">
            {index > 0 ? (
              <span aria-hidden="true" className="text-muted-foreground">
                ·
              </span>
            ) : null}
            <a
              href={link.href}
              target="_blank"
              rel="noopener noreferrer"
              className="underline underline-offset-4"
              onClick={() => onPathChosen?.("migration")}
            >
              {link.label}
            </a>
          </span>
        ))}
      </div>
      <details className="group rounded-md border" open={createdKey !== undefined || undefined}>
        <summary className="cursor-pointer px-3 py-2 text-body font-medium">Manual setup</summary>
        <div className="flex flex-col gap-3 px-3 pb-3">
          {canConnect && secret === undefined && onKeyCreated !== undefined ? (
            <KeyInPlace
              org={org}
              project={project}
              created={createdKey}
              onCreated={(created) => {
                onKeyCreated(created);
                onPathChosen?.("manual");
              }}
              slugHint={naming?.form ? SLUG_HINT_KEY : undefined}
            />
          ) : null}
          <SnippetTabs
            origin={origin}
            apiKey={secret ?? createdKey ?? PLACEHOLDER_KEY}
            onCopied={() => onPathChosen?.("manual")}
          />
        </div>
      </details>
    </section>
  );
}

/**
 * The copy button of the agent prompt: the icon turns into a check for 1.5 s. `onCopied` runs
 * after a successful write.
 */
function PromptButton({ value, onCopied }: { value: string; onCopied?: () => void }) {
  const [copied, setCopied] = useState(false);

  useEffect(() => {
    if (!copied) {
      return;
    }
    const timer = window.setTimeout(() => {
      setCopied(false);
    }, 1_500);
    return () => {
      window.clearTimeout(timer);
    };
  }, [copied]);

  return (
    <Button
      type="button"
      variant="outline"
      className="w-fit"
      onClick={() => {
        void navigator.clipboard.writeText(value).then(
          () => {
            setCopied(true);
            onCopied?.();
          },
          () => {
            // The clipboard can reject the write. Leave the icon as it is.
          },
        );
      }}
    >
      {copied ? <Check aria-hidden="true" /> : <Bot aria-hidden="true" />}
      Copy prompt for your coding agent
    </Button>
  );
}

function DemoColumn({ onPathChosen }: { onPathChosen?: (path: FirstRunPath) => void }) {
  return (
    <section
      aria-labelledby="first-screen-demo"
      className="flex min-w-0 flex-col gap-4 md:border-l md:pl-8"
    >
      <h2 id="first-screen-demo" className="text-body font-medium">
        Explore the Demo org
      </h2>
      <p className="text-body text-muted-foreground">
        Browse a sample support bot: its traces, sessions, scores and dashboards. Nothing you do
        there touches your project.
      </p>
      <Button asChild variant="outline" className="w-fit">
        <Link
          to="/$org/$project/traces"
          params={{ org: DEMO_ORG_SLUG, project: DEMO_PROJECT_SLUG }}
          onClick={() => onPathChosen?.("demo")}
        >
          Open the Demo org
        </Link>
      </Button>
    </section>
  );
}
