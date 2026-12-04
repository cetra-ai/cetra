import { useQueryClient, useSuspenseQuery } from "@tanstack/react-query";
import { createFileRoute, Link, redirect, useNavigate } from "@tanstack/react-router";
import { type FormEvent, useState } from "react";
import { authConfigQuery } from "@/api/auth";
import { $api } from "@/api/client";
import { fieldErrors, problemMessage, problemOf } from "@/api/problem";
import { meQuery } from "@/api/queries";
import type { Schema } from "@/api/types";
import { AuthLayout } from "@/components/auth/auth-layout";
import { NO_SIGN_IN_METHOD, RATE_LIMITED } from "@/components/auth/messages";
import { PasswordFields, passwordProblems } from "@/components/auth/password-fields";
import { OrDivider, ProviderButtons } from "@/components/auth/provider-buttons";
import { FormError } from "@/components/form/form-error";
import { SubmitButton } from "@/components/form/submit-button";
import { TextField } from "@/components/form/text-field";
import { FirstTraceScreen } from "@/components/onboarding/first-trace";
import { parseSetupSearch } from "@/lib/search/auth";
import { PRODUCT_NAME } from "@/product";

export const Route = createFileRoute("/setup/")({
  validateSearch: (search) => parseSetupSearch(search),
  beforeLoad: async ({ context }) => {
    const config = await context.queryClient.ensureQueryData(authConfigQuery);
    if (!config.setup_required) {
      throw redirect({ to: "/login" });
    }
  },
  component: SetupPage,
});

/** What a successful setup created. Held in `SetupPage`, so it survives the token leaving the URL. */
type Created = {
  org: string;
  project: string;
  projectId: string;
  projectName: string;
  secret: string;
  userId: string;
};

function SetupPage() {
  const { data: config } = useSuspenseQuery(authConfigQuery);
  const { token } = Route.useSearch();
  const [created, setCreated] = useState<Created>();
  if (created) {
    return (
      <FirstTraceScreen
        org={created.org}
        project={created.project}
        projectId={created.projectId}
        projectName={created.projectName}
        secret={created.secret}
        userId={created.userId}
      />
    );
  }
  if (token === undefined) {
    return (
      <AuthLayout title={`Set up ${PRODUCT_NAME}`}>
        <p className="text-body">
          Open the setup link printed in the server log when it started. It looks like{" "}
          <code className="rounded border border-border/60 bg-foreground/[0.04] px-1.5 py-0.5 font-mono text-caption">
            {window.location.origin}/setup?token=…
          </code>
          .
        </p>
      </AuthLayout>
    );
  }
  return <SetupForm token={token} config={config} onCreated={setCreated} />;
}

/** The message above the submit button for a failed `POST /api/auth/setup`. */
function setupFormError(error: unknown): string | undefined {
  if (error === null || error === undefined) {
    return undefined;
  }
  const problem = problemOf(error);
  if (problem?.status === 403) {
    return "The setup token is wrong. Copy the full link from the server log again.";
  }
  if (problem?.status === 409) {
    return "This server is already set up.";
  }
  if (problem?.status === 429) {
    return RATE_LIMITED;
  }
  if (problem?.status === 400 && Object.keys(fieldErrors(error)).length > 0) {
    return undefined;
  }
  return problemMessage(error, "Setup failed. Try again.");
}

function SetupForm({
  token,
  config,
  onCreated,
}: {
  token: string;
  config: Schema<"AuthConfig">;
  onCreated: (created: Created) => void;
}) {
  const queryClient = useQueryClient();
  const navigate = useNavigate();
  const [name, setName] = useState("");
  const [email, setEmail] = useState("");
  const [password, setPassword] = useState("");
  const [confirm, setConfirm] = useState("");
  const [orgName, setOrgName] = useState("");
  const [projectName, setProjectName] = useState("");
  const [clientErrors, setClientErrors] = useState<Record<string, string>>({});
  // gcTime 0: the request holds the password and the setup token, the response the
  // secret key, shown once (D-L-5, README § Pitfalls). onSuccess in the hook options:
  // it navigates, which unmounts this form and would drop a `mutate` callback.
  const setup = $api.useMutation("post", "/api/auth/setup", {
    gcTime: 0,
    onSuccess: (response) => {
      void queryClient.invalidateQueries({ queryKey: authConfigQuery.queryKey });
      queryClient.removeQueries({ queryKey: meQuery.queryKey });
      onCreated({
        org: response.org.slug,
        project: response.project.slug,
        projectId: response.project.id,
        projectName: response.project.name,
        secret: response.secret_key,
        userId: response.user.id,
      });
      setup.reset();
      // The one-time token leaves the URL; the created state above keeps the screen.
      void navigate({ to: "/setup", search: { token: undefined }, replace: true });
    },
  });
  const server = fieldErrors(setup.error);
  const formError = setupFormError(setup.error);

  function onSubmit(event: FormEvent) {
    event.preventDefault();
    setup.reset();
    const errors: Record<string, string> = { ...passwordProblems(password, confirm) };
    if (email.trim().length === 0) {
      errors.email = "Enter your email address.";
    }
    if (orgName.trim().length === 0) {
      errors.org_name = "Enter an organization name.";
    }
    if (projectName.trim().length === 0) {
      errors.project_name = "Enter a project name.";
    }
    setClientErrors(errors);
    if (Object.keys(errors).length > 0) {
      return;
    }
    const trimmedName = name.trim();
    setup.mutate({
      body: {
        setup_token: token,
        email: email.trim(),
        password,
        org_name: orgName.trim(),
        project_name: projectName.trim(),
        ...(trimmedName.length > 0 ? { name: trimmedName } : {}),
      },
    });
  }

  return (
    <AuthLayout
      title={`Set up ${PRODUCT_NAME}`}
      description="Create the first admin account, organization and project."
    >
      {config.providers.length > 0 ? (
        <>
          <p className="text-body font-medium">Set up with single sign-on</p>
          <ProviderButtons
            providers={config.providers}
            redirect="/setup/workspace"
            setupToken={token}
          />
          {config.password_enabled ? <OrDivider /> : null}
        </>
      ) : null}
      {config.password_enabled ? (
        <form noValidate onSubmit={onSubmit} className="flex flex-col gap-6">
          <fieldset className="flex flex-col gap-4">
            <legend className="mb-2 text-body font-medium">You</legend>
            <TextField
              id="name"
              label="Name (optional)"
              autoComplete="name"
              maxLength={100}
              value={name}
              onChange={setName}
              disabled={setup.isPending}
              error={server.name}
            />
            <TextField
              id="email"
              label="Email"
              type="email"
              autoComplete="email"
              required
              value={email}
              onChange={setEmail}
              disabled={setup.isPending}
              error={clientErrors.email ?? server.email}
            />
            <PasswordFields
              password={password}
              confirm={confirm}
              onPasswordChange={setPassword}
              onConfirmChange={setConfirm}
              passwordError={clientErrors.password ?? server.password}
              confirmError={clientErrors.confirm}
              disabled={setup.isPending}
            />
          </fieldset>
          <fieldset className="flex flex-col gap-4">
            <legend className="mb-2 text-body font-medium">Organization</legend>
            <TextField
              id="org_name"
              label="Organization name"
              required
              maxLength={100}
              description="You can rename it later."
              value={orgName}
              onChange={setOrgName}
              disabled={setup.isPending}
              error={clientErrors.org_name ?? server.org_name}
            />
          </fieldset>
          <fieldset className="flex flex-col gap-4">
            <legend className="mb-2 text-body font-medium">Project</legend>
            <TextField
              id="project_name"
              label="Project name"
              required
              maxLength={100}
              value={projectName}
              onChange={setProjectName}
              disabled={setup.isPending}
              error={clientErrors.project_name ?? server.project_name}
            />
          </fieldset>
          <FormError message={formError} />
          {problemOf(setup.error)?.status === 409 ? (
            <Link to="/login" className="text-body underline-offset-4 hover:underline">
              Sign in
            </Link>
          ) : null}
          <SubmitButton pending={setup.isPending}>Create account and project</SubmitButton>
        </form>
      ) : null}
      {!config.password_enabled && config.providers.length === 0 ? (
        <p className="text-body">{NO_SIGN_IN_METHOD}</p>
      ) : null}
    </AuthLayout>
  );
}
