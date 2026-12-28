"use client";

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { usePathname, useRouter } from "next/navigation";
import { createContext, useContext, useEffect, type ReactNode } from "react";
import { ApiError, api, data, onSignedOut, setCsrfToken, type Schemas } from "./client";

export type Session = Schemas["SessionInfo"];
export type Me = Schemas["Me"];

interface SessionValue {
  session: Session;
  me: Me;
  /** Whether the person holds `permission` anywhere: at the instance, or in some org or team. */
  can: (permission: string) => boolean;
  /** Whether the person holds `permission` on this one resource. */
  canAt: (permission: string, at: Scope) => boolean;
}

/** A resource, with the scopes above it, as the gateway matches grants against it. */
export type Scope =
  | { type: "instance" }
  | { type: "organization"; id: string }
  | { type: "team"; id: string; org?: string | null }
  | { type: "project"; id: string; team: string; org?: string | null };

const SessionContext = createContext<SessionValue | null>(null);

export function useSession(): SessionValue {
  const value = useContext(SessionContext);
  if (!value) throw new Error("useSession outside <SessionProvider>");
  return value;
}

/** Where to send someone to sign in, so they come back to where they were. */
export function signInPath(returnTo: string) {
  return returnTo && returnTo !== "/" ? `/login?return_to=${encodeURIComponent(returnTo)}` : "/login";
}

/**
 * Whether the person holds `permission` in some scope, as the gateway decides it
 * (`Principal::has`): a grant names it exactly or `*`, and the credential in use allows it.
 * The gateway still checks every request; this only decides what to show.
 */
export function holds(me: Me, permission: string): boolean {
  if (me.is_master) return true;
  return credentialAllows(me, permission) && me.grants.some((g) => g.permissions.some((p) => p === "*" || p === permission));
}

/** Whether the credential in use (a session or an admin-scoped key) reaches `permission`. */
function credentialAllows(me: Me, permission: string): boolean {
  return me.scopes.some((s) => s === "admin" || (s === "admin:read" && permission.endsWith(":read")) || s === `admin:${permission}`);
}

/**
 * Whether the person holds `permission` on `at` (`Principal::has` with a resource): a grant at
 * the instance covers everything, one in an organization covers it and its teams and projects,
 * one in a team covers it and its projects.
 */
export function holdsAt(me: Me, permission: string, at: Scope): boolean {
  if (me.is_master) return true;
  if (!credentialAllows(me, permission)) return false;
  return me.grants
    .filter((g) => g.permissions.some((p) => p === "*" || p === permission))
    .some((g) => {
      if (g.scope_type === "instance") return true;
      switch (at.type) {
        case "instance":
          return false;
        case "organization":
          return g.scope_type === "organization" && g.scope_id === at.id;
        case "team":
          return (g.scope_type === "organization" && !!at.org && g.scope_id === at.org) || (g.scope_type === "team" && g.scope_id === at.id);
        case "project":
          return (
            (g.scope_type === "organization" && !!at.org && g.scope_id === at.org) ||
            (g.scope_type === "team" && g.scope_id === at.team) ||
            (g.scope_type === "project" && g.scope_id === at.id)
          );
      }
    });
}

/** Loads the session and who it is, and keeps people out of the app when they are signed out. */
export function SessionProvider({ children, fallback }: { children: ReactNode; fallback: ReactNode }) {
  const router = useRouter();
  const pathname = usePathname();
  const queryClient = useQueryClient();

  const sessionQuery = useQuery({
    queryKey: ["session"],
    queryFn: () => data(api.GET("/auth/session")),
    retry: (failures, error) => !(error instanceof ApiError && error.status === 401) && failures < 2,
    staleTime: 5 * 60_000,
  });
  const meQuery = useQuery({
    queryKey: ["me"],
    queryFn: () => data(api.GET("/admin/v1/me")),
    enabled: sessionQuery.isSuccess,
    staleTime: 5 * 60_000,
  });

  useEffect(() => setCsrfToken(sessionQuery.data?.csrf_token), [sessionQuery.data?.csrf_token]);

  const signedOut = sessionQuery.error instanceof ApiError && sessionQuery.error.status === 401;
  useEffect(() => {
    if (signedOut) router.replace(signInPath(pathname));
  }, [signedOut, router, pathname]);

  useEffect(
    () =>
      onSignedOut(() => {
        setCsrfToken(undefined);
        queryClient.clear();
        router.replace(signInPath(window.location.pathname));
      }),
    [queryClient, router],
  );

  if (sessionQuery.error && !signedOut) throw sessionQuery.error;
  if (meQuery.error) throw meQuery.error;
  if (!sessionQuery.data || !meQuery.data) return <>{fallback}</>;

  const me = meQuery.data;
  return (
    <SessionContext.Provider value={{ session: sessionQuery.data, me, can: (p) => holds(me, p), canAt: (p, at) => holdsAt(me, p, at) }}>
      {children}
    </SessionContext.Provider>
  );
}
