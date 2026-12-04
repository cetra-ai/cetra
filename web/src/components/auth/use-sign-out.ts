import { useQueryClient } from "@tanstack/react-query";
import { useNavigate } from "@tanstack/react-router";
import { clearUserData } from "@/api/auth";
import { $api } from "@/api/client";
import { meQuery } from "@/api/queries";
import { setSigningOut } from "@/api/session";
import type { Schema } from "@/api/types";
import { clearWaitingProject } from "@/lib/waiting-project";

/** POST /api/auth/logout, then /login?signed_out=1, which never starts a provider (D-S-6). A failed logout still leaves the page. */
export function useSignOut(): { signOut: () => void; pending: boolean } {
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  // onSettled in the hook options: the navigation unmounts the caller, which would
  // drop a callback passed to `mutate` (README § Pitfalls).
  const logout = $api.useMutation("post", "/api/auth/logout", {
    onSettled: () => {
      void navigate({ to: "/login", search: { signed_out: true } }).finally(() => {
        clearUserData(queryClient);
        setSigningOut(false);
      });
    },
  });
  return {
    pending: logout.isPending,
    signOut: () => {
      // The waiting project is the signed-in user's (D-FR-8): sign-out forgets it.
      const userId = queryClient.getQueryData<Schema<"Me">>(meQuery.queryKey)?.user.id;
      if (userId !== undefined) {
        clearWaitingProject(userId);
      }
      // From here until the navigation is done, the 401 handler must stay quiet.
      setSigningOut(true);
      logout.mutate({});
    },
  };
}
