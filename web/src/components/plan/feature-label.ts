import type { Schema } from "@/api/types";

export type Feature = Schema<"Feature">;

/** The name of each cell feature, as the Plan page lists it. */
export const FEATURE_NAMES: Record<Feature, string> = {
  retention_management: "Retention management",
  project_roles: "Project roles",
  sso_enforcement: "SSO enforcement",
  org_sso: "Single sign-on",
  saml: "SAML single sign-on",
  scim: "SCIM provisioning",
  audit_log: "Audit log",
};

/** What unlocks a feature, as shown next to a lock (D-P-15). */
export function featureOffer(feature: Feature): string {
  switch (feature) {
    case "retention_management":
      return "Available on the Pro plan";
    case "project_roles":
      return "Available with the Teams add-on or an enterprise licence";
    case "sso_enforcement":
      return "Available with an enterprise licence";
    case "org_sso":
      return "Available with the Teams add-on or an enterprise licence";
    case "saml":
      return "Available with an enterprise licence that includes SAML";
    case "scim":
      return "SCIM provisioning is part of the Enterprise plan and the self-hosted licence";
    case "audit_log":
      return "Available with Enterprise or an enterprise licence";
  }
}
