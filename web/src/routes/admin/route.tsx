import { createFileRoute, Link, Outlet } from "@tanstack/react-router";
import { $api } from "@/api/client";
import { Forbidden } from "@/components/forbidden";
import { TopBarLayout } from "@/components/shell/top-bar-layout";

export const Route = createFileRoute("/admin")({
  component: AdminLayout,
});

function AdminLayout() {
  const { data: me } = $api.useSuspenseQuery("get", "/api/auth/me");
  if (!me.user.is_instance_admin) {
    return (
      <TopBarLayout>
        <main className="flex-1 overflow-auto">
          <Forbidden description="Only instance admins can open this page." />
        </main>
      </TopBarLayout>
    );
  }
  return (
    <TopBarLayout>
      <main className="mx-auto flex w-full max-w-5xl flex-1 flex-col gap-5 overflow-auto px-6 py-6">
        <h1 className="text-heading font-semibold tracking-tight">Instance admin</h1>
        <nav aria-label="Instance admin" className="flex gap-5 border-b">
          <AdminTab to="/admin/users" label="Users" />
          <AdminTab to="/admin/settings" label="Settings" />
          <AdminTab to="/admin/audit-log" label="Audit log" />
        </nav>
        <Outlet />
      </main>
    </TopBarLayout>
  );
}

function AdminTab({
  to,
  label,
}: {
  to: "/admin/users" | "/admin/settings" | "/admin/audit-log";
  label: string;
}) {
  return (
    <Link
      to={to}
      className="focus-ring -mb-px rounded-t-sm border-b-2 px-1 py-2 text-body transition-colors hover:text-foreground"
      inactiveProps={{
        className: "border-transparent font-normal text-muted-foreground",
      }}
      activeProps={{
        "aria-current": "page",
        className: "border-primary font-medium text-foreground",
      }}
    >
      {label}
    </Link>
  );
}
