import { useQuery } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { meQuery } from "@/api/queries";
import { FirstScreen } from "@/components/onboarding/first-screen";
import { WAITING_LINE } from "@/components/onboarding/snippets";
import { useProject } from "@/components/shell/project-context";
import { track } from "@/lib/analytics";
import { demoOrgEnabled, isDemoOrg } from "@/lib/demo-org";
import { atLeast } from "@/lib/roles";

/** The traces page's empty state (D-FR-3): the first screen, or a note inside the Demo org. */
export function OnboardingPanel({
  origin,
  createdKey,
  onKeyCreated,
  nameForm,
  slugFixedNotice,
  onSlugFixed,
}: {
  origin: string;
  /** The key the key area created, held by the traces page. */
  createdKey: string | undefined;
  onKeyCreated: (secret: string) => void;
  /** `TracesPage`'s name area state for this project. */
  nameForm: boolean;
  slugFixedNotice: boolean;
  onSlugFixed: () => void;
}) {
  const { org, project, data } = useProject();
  if (isDemoOrg(org)) {
    return <DemoOrgNote />;
  }
  return (
    <div className="mx-auto flex w-full max-w-5xl flex-col gap-6 px-4 py-10">
      <div className="flex flex-col gap-1">
        <h2 className="text-title font-medium">Send your first trace</h2>
        <p className="text-body text-muted-foreground">{WAITING_LINE}</p>
      </div>
      <FirstScreen
        origin={origin}
        org={org}
        project={project}
        projectName={data.name}
        canConnect={atLeast(data.role, "admin")}
        demo={demoOrgEnabled()}
        createdKey={createdKey}
        onKeyCreated={onKeyCreated}
        naming={
          atLeast(data.role, "admin")
            ? { form: nameForm, fixedNotice: slugFixedNotice, onSlugFixed }
            : undefined
        }
        onPathChosen={(path) => {
          track({ name: "first_run.path_chosen", properties: { path } });
        }}
      />
    </div>
  );
}

/** The Demo org's note in place of the first screen: its projects can't receive traces. */
function DemoOrgNote() {
  const { data: me } = useQuery(meQuery);
  const own = me?.orgs.find((member) => !isDemoOrg(member.slug));
  return (
    <div className="mx-auto flex w-full max-w-2xl flex-col gap-2 px-4 py-10">
      <h2 className="text-title font-medium">No traces in this project</h2>
      <p className="text-body text-muted-foreground">
        Projects in the Demo org hold sample data and can't receive traces. Connect your app from
        one of your own projects.
      </p>
      {own ? (
        <Link
          to="/$org"
          params={{ org: own.slug }}
          className="w-fit text-body underline underline-offset-4"
        >
          Go to {own.name}
        </Link>
      ) : null}
    </div>
  );
}
