"use client";

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { LoaderCircleIcon, Trash2Icon, UploadIcon } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { toast } from "sonner";
import { useConfirm } from "@/components/confirm";
import { described, Field } from "@/components/forms/field";
import { ErrorState } from "@/components/states";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Skeleton } from "@/components/ui/skeleton";
import { api, data } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { brandingBody, brandingProblems, brandName, colourWarning, logoFileProblem, readableOn, type Branding } from "@/lib/branding";
import { relative } from "@/lib/format";

type View = Branding & { updated_by?: string | null; updated_at?: string | null };

/** The file as a `data:` URL. */
async function readFile(file: File): Promise<string> {
  const bytes = new Uint8Array(await file.arrayBuffer());
  let binary = "";
  for (let i = 0; i < bytes.length; i += 0x8000) binary += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
  return `data:${file.type};base64,${btoa(binary)}`;
}

/** The dashboard's name, logo and colour, for everyone and on the sign-in page. */
export function BrandingCard() {
  const { canAt } = useSession();
  const writable = canAt("roles:write", { type: "instance" });
  const queryClient = useQueryClient();
  const { confirm, dialog } = useConfirm();
  const saved = useQuery({ queryKey: ["branding"], queryFn: async () => (await data(api.GET("/admin/v1/branding"))) as unknown as View });
  const [form, setForm] = useState<Branding>({});
  const [logoError, setLogoError] = useState<string>();
  const [busy, setBusy] = useState(false);
  const file = useRef<HTMLInputElement>(null);

  // Filled from what is saved when it loads and whenever it is saved again, never over typing.
  const version = saved.data ? `${saved.data.updated_at ?? "default"}` : undefined;
  useEffect(() => {
    if (version === undefined || !saved.data) return;
    setForm({ name: saved.data.name ?? "", logo: saved.data.logo ?? "", primary_color: saved.data.primary_color ?? "" });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [version]);

  const problems = brandingProblems(form);
  const warning = colourWarning(form.primary_color);
  const refresh = () =>
    Promise.all(["branding", "sign-in-options", "effective-config"].map((k) => queryClient.invalidateQueries({ queryKey: [k] })));

  async function chooseLogo(f: File | undefined) {
    if (file.current) file.current.value = "";
    if (!f) return;
    const problem = logoFileProblem(f);
    setLogoError(problem);
    if (problem) return;
    try {
      const url = await readFile(f);
      setForm((b) => ({ ...b, logo: url }));
    } catch {
      setLogoError("That file could not be read.");
    }
  }

  async function save(e: React.FormEvent) {
    e.preventDefault();
    if (Object.keys(problems).length) return;
    setBusy(true);
    try {
      await data(api.PUT("/admin/v1/branding", { body: brandingBody(form) as never }));
      toast.success("Branding saved. Everyone sees it now.");
      await refresh();
    } catch (err) {
      toast.error(err instanceof Error ? err.message : "Could not save the branding.");
    } finally {
      setBusy(false);
    }
  }

  function reset() {
    confirm({
      title: "Go back to the default look?",
      body: "The name, logo and colour set here are removed, for everyone.",
      confirm: "Use the default",
      done: "Back to the default look",
      action: async () => {
        await data(api.DELETE("/admin/v1/branding"));
        setForm({ name: "", logo: "", primary_color: "" });
        await refresh();
      },
    });
  }

  const changed = !!(saved.data?.name || saved.data?.logo || saved.data?.primary_color);
  const colour = form.primary_color || "";
  return (
    <Card id="branding">
      <CardHeader>
        <CardTitle>Branding</CardTitle>
        <CardDescription>
          The name, logo and colour this dashboard shows, to everyone and on the sign-in page.
          {saved.data?.updated_by && saved.data.updated_at && ` Changed ${relative(saved.data.updated_at)} by ${saved.data.updated_by}.`}
        </CardDescription>
      </CardHeader>
      <CardContent>
        {saved.error ? (
          <ErrorState error={saved.error} retry={() => saved.refetch()} />
        ) : !saved.data || version === undefined ? (
          <Skeleton className="h-48" />
        ) : (
          <form className="grid gap-4 md:grid-cols-[1fr_auto]" onSubmit={save} aria-label="Branding">
            <fieldset className="grid gap-4" disabled={!writable || busy}>
              <Field id="brand-name" label="Name" hint="Shown in place of LLMVega. Leave empty for the default." error={problems.name}>
                <Input {...described("brand-name", problems.name, true)} value={form.name ?? ""} maxLength={80} onChange={(e) => setForm({ ...form, name: e.target.value })} />
              </Field>
              <Field id="brand-colour" label="Colour" hint="Of buttons, links and outlines, as #rrggbb. Leave empty for the default." error={problems.primary_color ?? warning}>
                <div className="flex items-center gap-2">
                  <input
                    type="color"
                    aria-label="Pick a colour"
                    className="h-9 w-12 shrink-0 cursor-pointer rounded-md border bg-transparent p-1"
                    value={/^#[0-9a-f]{6}$/i.test(colour) ? colour : "#000000"}
                    onChange={(e) => setForm({ ...form, primary_color: e.target.value })}
                  />
                  <Input {...described("brand-colour", problems.primary_color ?? warning, true)} value={colour} placeholder="#0a7d4f" onChange={(e) => setForm({ ...form, primary_color: e.target.value.trim() })} />
                </div>
              </Field>
              <Field id="brand-logo" label="Logo" hint="A square PNG, JPEG or WebP image, at most 256 KB." error={logoError ?? problems.logo}>
                <div className="flex flex-wrap items-center gap-2">
                  <input ref={file} type="file" accept="image/png,image/jpeg,image/webp" className="sr-only" {...described("brand-logo", logoError ?? problems.logo, true)} onChange={(e) => chooseLogo(e.target.files?.[0])} />
                  <Button type="button" variant="outline" onClick={() => file.current?.click()}>
                    <UploadIcon /> {form.logo ? "Choose another" : "Choose an image"}
                  </Button>
                  {form.logo && (
                    <Button type="button" variant="ghost" onClick={() => setForm({ ...form, logo: "" })}>
                      <Trash2Icon /> No logo
                    </Button>
                  )}
                </div>
              </Field>
              {writable && (
                <div className="flex flex-wrap gap-2">
                  <Button type="submit" disabled={busy || Object.keys(problems).length > 0}>
                    {busy && <LoaderCircleIcon className="animate-spin" />} Save
                  </Button>
                  {changed && (
                    <Button type="button" variant="outline" onClick={reset}>
                      Use the default look
                    </Button>
                  )}
                </div>
              )}
            </fieldset>
            <div className="grid content-start gap-2" aria-label="Preview" role="group">
              <p className="text-xs font-medium text-muted-foreground">Preview</p>
              <div className="flex w-56 flex-col gap-3 rounded-lg border p-4" data-testid="brand-preview">
                <span className="flex items-center gap-2 font-semibold">
                  {form.logo ? (
                    // eslint-disable-next-line @next/next/no-img-element
                    <img src={form.logo} alt="The logo" className="size-6 rounded-md object-contain" />
                  ) : (
                    <span aria-hidden className="grid size-6 place-items-center rounded-md bg-primary text-xs text-primary-foreground" style={problems.primary_color || !colour ? undefined : { background: colour, color: readableOn(colour) }}>
                      {brandName(form).slice(0, 1).toUpperCase()}
                    </span>
                  )}
                  <span className="truncate">{brandName(form)}</span>
                </span>
                <span className="inline-flex h-8 items-center justify-center rounded-md bg-primary px-3 text-sm font-medium text-primary-foreground" style={problems.primary_color || !colour ? undefined : { background: colour, color: readableOn(colour) }}>
                  A button
                </span>
              </div>
            </div>
          </form>
        )}
      </CardContent>
      {dialog}
    </Card>
  );
}
