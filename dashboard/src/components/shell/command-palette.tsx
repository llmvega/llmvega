"use client";

import { useQuery } from "@tanstack/react-query";
import { SearchIcon } from "lucide-react";
import { useRouter } from "next/navigation";
import { useTheme } from "next-themes";
import { useEffect, useMemo, useRef, useState } from "react";
import { displayName } from "@/components/keys/status";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogTitle } from "@/components/ui/dialog";
import { api, data } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { opensPalette, rankCommands, step, type Command } from "@/lib/palette";
import { cn } from "@/lib/utils";
import { NAV } from "./nav";

function typingIn(target: EventTarget | null): boolean {
  const el = target as HTMLElement | null;
  return !!el && (el.isContentEditable || ["INPUT", "TEXTAREA", "SELECT"].includes(el.tagName));
}

/** Records whose names match, from the lists the person may read. */
function useRecords(q: string, open: boolean): Command[] {
  const { can } = useSession();
  const enabled = open && q.trim().length > 1;
  const query = { params: { query: { limit: "200" } } };
  const teams = useQuery({ queryKey: ["teams", "all"], queryFn: () => data(api.GET("/admin/v1/teams", query)), enabled: enabled && can("teams:read"), retry: false });
  const orgs = useQuery({ queryKey: ["organizations", "all"], queryFn: () => data(api.GET("/admin/v1/organizations", query)), enabled: enabled && can("organizations:read"), retry: false });
  const projects = useQuery({ queryKey: ["projects", "all"], queryFn: () => data(api.GET("/admin/v1/projects", query)), enabled: enabled && can("projects:read"), retry: false });
  const keys = useQuery({
    queryKey: ["keys", "palette"],
    queryFn: () => data(api.GET("/admin/v1/keys", { params: { query: { limit: "200", sort: "name" } } })),
    enabled,
    retry: false,
    staleTime: 30_000,
  });
  const users = useQuery({
    queryKey: ["users", "search", q.trim()],
    queryFn: () => data(api.GET("/admin/v1/users", { params: { query: { q: q.trim(), limit: "10" } } })),
    enabled: enabled && can("users:read"),
    retry: false,
  });
  return [
    ...(keys.data?.data ?? []).map((k) => ({ id: `key:${k.id}`, label: displayName(k), group: "Records" as const, detail: "Key", keywords: [k.key_prefix], href: `/keys/${k.id}` })),
    ...(users.data?.data ?? []).map((u) => ({ id: `user:${u.id}`, label: u.name || u.email, group: "Records" as const, detail: "Person", keywords: [u.email], href: `/users/${u.id}` })),
    ...(teams.data?.data ?? []).map((t) => ({ id: `team:${t.id}`, label: t.name, group: "Records" as const, detail: "Team", href: `/teams/${t.id}` })),
    ...(projects.data?.data ?? []).map((p) => ({ id: `project:${p.id}`, label: p.name, group: "Records" as const, detail: "Project", href: `/projects/${p.id}` })),
    ...(orgs.data?.data ?? []).map((o) => ({ id: `organization:${o.id}`, label: o.name, group: "Records" as const, detail: "Organization", href: `/organizations/${o.id}` })),
  ];
}

/** Opens with ⌘K, Ctrl+K or `/`: goes to a page or a record, or changes the theme or signs out. */
export function CommandPalette({ signOut }: { signOut: () => void }) {
  const [open, setOpen] = useState(false);
  const [q, setQ] = useState("");
  const [active, setActive] = useState(0);
  const router = useRouter();
  const { can } = useSession();
  const { setTheme } = useTheme();
  const list = useRef<HTMLUListElement>(null);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (opensPalette(e, typingIn(e.target))) {
        e.preventDefault();
        setOpen((o) => !o);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);

  const pages = useMemo<Command[]>(
    () =>
      NAV.flatMap((section) =>
        section.items
          .filter((item) => !item.permission || can(item.permission))
          .map((item) => ({ id: `page:${item.href}`, label: item.label, group: "Pages" as const, detail: section.label, keywords: section.label ? [section.label] : [], href: item.href })),
      ),
    [can],
  );
  const actions: Command[] = [
    { id: "theme:light", label: "Light theme", group: "Actions", keywords: ["appearance", "theme"], run: () => setTheme("light") },
    { id: "theme:dark", label: "Dark theme", group: "Actions", keywords: ["appearance", "theme"], run: () => setTheme("dark") },
    { id: "theme:system", label: "Theme as the system's", group: "Actions", keywords: ["appearance", "theme", "system"], run: () => setTheme("system") },
    { id: "sign-out", label: "Sign out", group: "Actions", keywords: ["log out"], run: signOut },
  ];
  const records = useRecords(q, open);
  const results = rankCommands([...pages, ...(q.trim().length > 1 ? records : []), ...actions], q);
  const current = Math.min(active, Math.max(results.length - 1, 0));

  useEffect(() => {
    list.current?.querySelector(`[data-index="${current}"]`)?.scrollIntoView({ block: "nearest" });
  }, [current]);

  function choose(c: Command | undefined) {
    if (!c) return;
    setOpen(false);
    setQ("");
    setActive(0);
    if (c.href) router.push(c.href);
    c.run?.();
  }

  function onKeyDown(e: React.KeyboardEvent) {
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      setActive(step(current, e.key === "ArrowDown" ? 1 : -1, results.length));
    } else if (e.key === "Enter") {
      e.preventDefault();
      choose(results[current]);
    }
  }

  let lastGroup: string | undefined;
  return (
    <>
      <Button variant="outline" size="sm" className="w-full max-w-64 justify-start gap-2 text-muted-foreground" onClick={() => setOpen(true)} aria-keyshortcuts="Meta+K Control+K">
        <SearchIcon /> <span className="flex-1 text-left">Search or jump to…</span>
        <kbd className="hidden rounded border px-1.5 text-[10px] sm:inline">⌘K</kbd>
      </Button>
      <Dialog
        open={open}
        onOpenChange={(o) => {
          setOpen(o);
          if (!o) {
            setQ("");
            setActive(0);
          }
        }}
      >
        <DialogContent className="top-[20%] translate-y-0 gap-0 p-0 sm:max-w-xl" closable={false}>
          <DialogTitle className="sr-only">Search or jump to</DialogTitle>
          <DialogDescription className="sr-only">Type to find a page, a key, a person, a team, a project or an organization, or an action. Arrow keys move; Enter goes.</DialogDescription>
          <div className="flex items-center gap-2 border-b px-3">
            <SearchIcon className="size-4 text-muted-foreground" aria-hidden />
            <input
              autoFocus
              role="combobox"
              aria-expanded
              aria-controls="palette-results"
              aria-activedescendant={results[current] ? `palette-${current}` : undefined}
              aria-label="Search or jump to"
              className="h-12 flex-1 bg-transparent text-sm outline-none placeholder:text-muted-foreground"
              placeholder="Pages, keys, people, teams, actions…"
              value={q}
              onChange={(e) => {
                setQ(e.target.value);
                setActive(0);
              }}
              onKeyDown={onKeyDown}
            />
          </div>
          <ul id="palette-results" role="listbox" aria-label="Results" ref={list} className="max-h-80 overflow-y-auto p-2">
            {results.length === 0 && <li className="px-2 py-6 text-center text-sm text-muted-foreground">Nothing matches.</li>}
            {results.map((c, i) => {
              const heading = c.group !== lastGroup ? c.group : undefined;
              lastGroup = c.group;
              return (
                <li key={c.id} role="presentation">
                  {heading && <p className="px-2 pt-2 pb-1 text-xs font-medium text-muted-foreground" role="presentation">{heading}</p>}
                  <div
                    id={`palette-${i}`}
                    data-index={i}
                    role="option"
                    aria-selected={i === current}
                    className={cn("flex cursor-pointer items-center justify-between gap-2 rounded-md px-2 py-1.5 text-sm", i === current && "bg-accent")}
                    onMouseMove={() => setActive(i)}
                    onClick={() => choose(c)}
                  >
                    <span className="truncate">{c.label}</span>
                    {c.detail && <span className="shrink-0 text-xs text-muted-foreground">{c.detail}</span>}
                  </div>
                </li>
              );
            })}
          </ul>
        </DialogContent>
      </Dialog>
    </>
  );
}
