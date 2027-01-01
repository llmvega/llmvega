"use client";

import { useQuery } from "@tanstack/react-query";
import { useEffect } from "react";
import { api, data } from "@/lib/api/client";
import { brandingVariables, brandName, DEFAULT_NAME, type Branding } from "@/lib/branding";
import { cn } from "@/lib/utils";

/** The sign-in options, which carry the branding, so they are read before anyone signs in. */
export function useSignInOptions() {
  return useQuery({ queryKey: ["sign-in-options"], queryFn: () => data(api.GET("/auth/providers")), staleTime: 60_000 });
}

export function useBranding(): Branding | undefined {
  return useSignInOptions().data?.branding as Branding | undefined;
}

/** The logo, or the name's first letter, and the name. */
export function BrandMark({ size = "sm", className }: { size?: "sm" | "lg"; className?: string }) {
  const branding = useBranding();
  const name = brandName(branding);
  const box = size === "lg" ? "size-7 text-sm" : "size-6 text-xs";
  return (
    <span className={cn("flex min-w-0 items-center gap-2 font-semibold", className)} data-testid="brand">
      {branding?.logo ? (
        // A data: URL the gateway has checked is a PNG, JPEG or WebP image; next/image adds nothing here.
        // eslint-disable-next-line @next/next/no-img-element
        <img src={branding.logo} alt="" className={cn(box, "shrink-0 rounded-md object-contain")} />
      ) : name === DEFAULT_NAME ? (
        <LLMVegaMark className={cn(box, "shrink-0")} />
      ) : (
        <span aria-hidden className={cn(box, "grid shrink-0 place-items-center rounded-md bg-primary text-primary-foreground")}>
          {name.slice(0, 1).toUpperCase()}
        </span>
      )}
      <span className="truncate">{name}</span>
    </span>
  );
}

/** LLMVega's own mark, for the default look: a V with a star. Flat colours, so copies on one page need no ids. */
function LLMVegaMark({ className }: { className?: string }) {
  return (
    <svg viewBox="0 0 512 512" aria-hidden className={className}>
      <rect width="512" height="512" rx="112" fill="#2b38a8" />
      <path d="M112 150 L224 396 L330 196" fill="none" stroke="#fff" strokeWidth="72" strokeLinecap="round" strokeLinejoin="round" />
      <path d="M366,76 L385,129 L442,131 L397,166 L413,221 L366,189 L319,221 L335,166 L290,131 L347,129 Z" fill="#ffbf3c" stroke="#ffbf3c" strokeWidth="14" strokeLinejoin="round" />
    </svg>
  );
}

/** Puts the branding's colour in use, and its name in the tab's title. */
export function BrandStyle() {
  const branding = useBranding();
  const vars = brandingVariables(branding);
  const key = JSON.stringify(vars);
  const name = branding?.name?.trim();
  useEffect(() => {
    const root = document.documentElement;
    const set = Object.entries(JSON.parse(key) as Record<string, string>);
    for (const [k, v] of set) root.style.setProperty(k, v);
    return () => {
      for (const [k] of set) root.style.removeProperty(k);
    };
  }, [key]);
  useEffect(() => {
    if (!name) return;
    const swap = () => {
      if (document.title.endsWith("· LLMVega")) document.title = document.title.replace(/· LLMVega$/, `· ${name}`);
      else if (document.title === "LLMVega") document.title = name;
    };
    swap();
    const watch = new MutationObserver(swap);
    const title = document.querySelector("title");
    if (title) watch.observe(title, { childList: true });
    return () => watch.disconnect();
  }, [name]);
  return null;
}
