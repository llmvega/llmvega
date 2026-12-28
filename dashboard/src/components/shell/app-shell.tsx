"use client";

import { useQueryClient } from "@tanstack/react-query";
import { KeyRoundIcon, LogOutIcon, MenuIcon, MonitorIcon, MoonIcon, SunIcon } from "lucide-react";
import Link from "next/link";
import { usePathname, useRouter } from "next/navigation";
import { useTheme } from "next-themes";
import { useState, type ReactNode } from "react";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuLabel,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { api, data, setCsrfToken } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { cn } from "@/lib/utils";
import { BrandMark, BrandStyle } from "./brand";
import { CommandPalette } from "./command-palette";
import { isActive, NAV } from "./nav";

function Sidebar({ onNavigate }: { onNavigate?: () => void }) {
  const pathname = usePathname();
  const { can } = useSession();
  return (
    <nav aria-label="Main" className="flex flex-col gap-5 p-3">
      {NAV.map((section, i) => {
        const items = section.items.filter((item) => !item.permission || can(item.permission));
        if (items.length === 0) return null;
        return (
          <div key={section.label ?? i} className="grid gap-1">
            {section.label && <p className="px-2 pb-1 text-xs font-medium text-muted-foreground">{section.label}</p>}
            {items.map((item) => {
              const active = isActive(pathname, item.href);
              return (
                <Link
                  key={item.href}
                  href={item.href}
                  onClick={onNavigate}
                  aria-current={active ? "page" : undefined}
                  className={cn(
                    "flex items-center gap-2 rounded-md px-2 py-1.5 text-sm transition-colors hover:bg-accent [&_svg]:size-4",
                    active ? "bg-accent font-medium" : "text-muted-foreground",
                  )}
                >
                  <item.icon aria-hidden /> {item.label}
                </Link>
              );
            })}
          </div>
        );
      })}
    </nav>
  );
}

function useSignOut() {
  const router = useRouter();
  const queryClient = useQueryClient();
  return async function signOut() {
    try {
      await data(api.POST("/auth/logout"));
    } catch {
      toast.error("Could not sign out. Try again.");
      return;
    }
    setCsrfToken(undefined);
    queryClient.clear();
    router.replace("/login");
  };
}

function UserMenu({ signOut }: { signOut: () => void }) {
  const { session } = useSession();
  const { theme, setTheme } = useTheme();
  const user = session.user;

  const initials = (user.name || user.email).slice(0, 1).toUpperCase();
  return (
    <DropdownMenu>
      <DropdownMenuTrigger asChild>
        <Button variant="ghost" size="sm" className="gap-2" aria-label="Account">
          <span className="grid size-6 place-items-center rounded-full bg-primary text-xs text-primary-foreground">{initials}</span>
          <span className="hidden max-w-48 truncate sm:inline">{user.name || user.email}</span>
        </Button>
      </DropdownMenuTrigger>
      <DropdownMenuContent align="end" className="w-56">
        <DropdownMenuLabel className="grid">
          <span className="truncate">{user.name || "Signed in"}</span>
          <span className="truncate text-xs font-normal text-muted-foreground">{user.email}</span>
        </DropdownMenuLabel>
        <DropdownMenuSeparator />
        <DropdownMenuLabel className="text-xs font-normal text-muted-foreground">Theme</DropdownMenuLabel>
        {(
          [
            ["light", "Light", SunIcon],
            ["dark", "Dark", MoonIcon],
            ["system", "System", MonitorIcon],
          ] as const
        ).map(([value, label, Icon]) => (
          <DropdownMenuItem key={value} onSelect={() => setTheme(value)} aria-checked={theme === value} role="menuitemradio">
            <Icon /> {label}
            {theme === value && <span className="ml-auto text-xs">✓</span>}
          </DropdownMenuItem>
        ))}
        <DropdownMenuSeparator />
        <DropdownMenuItem asChild>
          <Link href="/account/password">
            <KeyRoundIcon /> Change password
          </Link>
        </DropdownMenuItem>
        <DropdownMenuItem onSelect={signOut}>
          <LogOutIcon /> Sign out
        </DropdownMenuItem>
      </DropdownMenuContent>
    </DropdownMenu>
  );
}

export function AppShell({ children }: { children: ReactNode }) {
  const [open, setOpen] = useState(false);
  const signOut = useSignOut();
  return (
    <div className="flex min-h-svh">
      <BrandStyle />
      <aside className="hidden w-56 shrink-0 border-r bg-sidebar md:block">
        <div className="flex h-14 items-center border-b px-4">
          <BrandMark />
        </div>
        <Sidebar />
      </aside>
      {open && (
        <div className="fixed inset-0 z-40 md:hidden">
          <button className="absolute inset-0 bg-black/40" aria-label="Close the menu" onClick={() => setOpen(false)} />
          <aside className="absolute inset-y-0 left-0 w-64 overflow-y-auto border-r bg-sidebar">
            <div className="flex h-14 items-center border-b px-4">
              <BrandMark />
            </div>
            <Sidebar onNavigate={() => setOpen(false)} />
          </aside>
        </div>
      )}
      <div className="flex min-w-0 flex-1 flex-col">
        <header className="flex h-14 items-center justify-between gap-2 border-b px-4">
          <Button variant="ghost" size="icon" className="md:hidden" aria-label="Open the menu" onClick={() => setOpen(true)}>
            <MenuIcon />
          </Button>
          <div className="flex flex-1 justify-center">
            <CommandPalette signOut={signOut} />
          </div>
          <UserMenu signOut={signOut} />
        </header>
        <main className="mx-auto w-full max-w-7xl flex-1 space-y-6 p-4 md:p-6">{children}</main>
      </div>
    </div>
  );
}
