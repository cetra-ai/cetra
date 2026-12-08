import { CopyButton } from "@/components/copy-button";
import {
  envSnippet,
  otelSnippet,
  PLACEHOLDER_KEY,
  pythonSnippet,
  sdkInfersBaseUrl,
  typescriptSnippet,
  vercelSnippet,
} from "@/components/onboarding/snippets";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";

const TABS = [
  { id: "otel", label: "OTel env vars", env: otelSnippet, code: undefined },
  { id: "python", label: "Python", env: envSnippet, code: pythonSnippet },
  { id: "typescript", label: "TypeScript", env: envSnippet, code: typescriptSnippet },
  { id: "vercel", label: "Vercel AI SDK", env: envSnippet, code: vercelSnippet },
] as const;

function SnippetBlock({
  value,
  label,
  onCopied,
}: {
  value: string;
  label: string;
  onCopied?: () => void;
}) {
  return (
    <div className="relative rounded-md border bg-muted/40">
      <div className="absolute top-2 right-2">
        <CopyButton value={value} label={label} onCopied={onCopied} />
      </div>
      <pre className="overflow-auto p-3 pr-10 font-mono text-caption whitespace-pre">{value}</pre>
    </div>
  );
}

export function SnippetTabs({
  origin,
  apiKey = PLACEHOLDER_KEY,
  onCopied,
}: {
  origin: string;
  apiKey?: string;
  onCopied?: () => void;
}) {
  const cloud = sdkInfersBaseUrl(origin, apiKey);
  return (
    <Tabs defaultValue="otel">
      <TabsList className="max-w-full">
        {TABS.map((tab) => (
          <TabsTrigger key={tab.id} value={tab.id}>
            {tab.label}
          </TabsTrigger>
        ))}
      </TabsList>
      {TABS.map((tab) => (
        <TabsContent key={tab.id} value={tab.id} className="flex flex-col gap-2">
          <SnippetBlock
            value={tab.env(origin, apiKey)}
            label={tab.id === "otel" ? tab.label : `${tab.label} environment`}
            onCopied={onCopied}
          />
          {tab.code ? (
            <SnippetBlock value={tab.code(cloud)} label={`${tab.label} code`} onCopied={onCopied} />
          ) : null}
        </TabsContent>
      ))}
    </Tabs>
  );
}
