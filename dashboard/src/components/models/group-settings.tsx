"use client";

import { zodResolver } from "@hookform/resolvers/zod";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { SlidersHorizontalIcon } from "lucide-react";
import Link from "next/link";
import { useState } from "react";
import { Controller, useForm } from "react-hook-form";
import { toast } from "sonner";
import { z } from "zod";
import { described, Field } from "@/components/forms/field";
import { ErrorState } from "@/components/states";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Textarea } from "@/components/ui/textarea";
import { api, data, type Schemas } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";

type Settings = Schemas["ModelGroupSettings"];

const schema = z.object({
  description: z.string().trim().max(500, "At most 500 characters."),
  cache: z.enum(["inherit", "on", "off"]),
  mode: z.enum(["inherit", "default_on", "default_off"]),
  ttl: z
    .string()
    .trim()
    .refine((v) => v === "" || (/^\d+$/.test(v) && Number(v) > 0), { message: "A whole number of seconds, at least 1." }),
});
type Values = z.infer<typeof schema>;

export function settingsValues(s: Settings | undefined): Values {
  return {
    description: s?.description ?? "",
    cache: s?.cache_enabled == null ? "inherit" : s.cache_enabled ? "on" : "off",
    mode: (s?.cache_mode as Values["mode"] | null | undefined) ?? "inherit",
    ttl: s?.cache_ttl_secs == null ? "" : String(s.cache_ttl_secs),
  };
}

/** The body `PUT /admin/v1/model_group_settings` takes; what is left out is cleared. */
export function settingsBody(name: string, v: Values) {
  return {
    name,
    description: v.description || null,
    cache_enabled: v.cache === "inherit" ? null : v.cache === "on",
    cache_mode: v.mode === "inherit" ? null : v.mode,
    cache_ttl_secs: v.ttl ? Number(v.ttl) : null,
  };
}

function cacheSummary(s: Settings | undefined) {
  if (!s || (s.cache_enabled == null && s.cache_mode == null && s.cache_ttl_secs == null)) return "The gateway's";
  const parts = [s.cache_enabled == null ? null : s.cache_enabled ? "Cached" : "Not cached", s.cache_mode === "default_off" ? "only when asked" : null, s.cache_ttl_secs ? `${s.cache_ttl_secs} s` : null];
  return parts.filter(Boolean).join(", ") || "The gateway's";
}

function SettingsForm({ name, current, onDone }: { name: string; current: Settings | undefined; onDone: () => void }) {
  const form = useForm<Values>({ resolver: zodResolver(schema), defaultValues: settingsValues(current) });
  const { errors, isSubmitting } = form.formState;
  const save = form.handleSubmit(async (v) => {
    try {
      await data(api.PUT("/admin/v1/model_group_settings", { body: settingsBody(name, v) }));
      toast.success("Settings saved");
      onDone();
    } catch (e) {
      toast.error(e instanceof Error ? e.message : "Could not save the settings.");
    }
  });
  return (
    <form className="grid gap-4" noValidate onSubmit={save}>
      <Field id="g-description" label="Description" hint="Shown in the model hub." error={errors.description?.message}>
        <Textarea {...described("g-description", errors.description?.message, true)} {...form.register("description")} />
      </Field>
      <Field id="g-cache" label="Cache" hint="A team's or a project's policy still comes first.">
        <Controller
          control={form.control}
          name="cache"
          render={({ field }) => (
            <Select value={field.value} onValueChange={field.onChange}>
              <SelectTrigger id="g-cache">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value="inherit">As the gateway is set</SelectItem>
                <SelectItem value="on">Cached</SelectItem>
                <SelectItem value="off">Not cached</SelectItem>
              </SelectContent>
            </Select>
          )}
        />
      </Field>
      <Field id="g-mode" label="What is cached">
        <Controller
          control={form.control}
          name="mode"
          render={({ field }) => (
            <Select value={field.value} onValueChange={field.onChange}>
              <SelectTrigger id="g-mode">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value="inherit">As the gateway is set</SelectItem>
                <SelectItem value="default_on">Everything, unless a request says not to</SelectItem>
                <SelectItem value="default_off">Only what asks with use-cache</SelectItem>
              </SelectContent>
            </Select>
          )}
        />
      </Field>
      <Field id="g-ttl" label="Kept for, in seconds" hint="Empty: as the gateway is set. Never longer than its longest." error={errors.ttl?.message}>
        <Input inputMode="numeric" {...described("g-ttl", errors.ttl?.message, true)} {...form.register("ttl")} />
      </Field>
      <div className="flex justify-end gap-2">
        <Button type="button" variant="outline" onClick={onDone}>
          Cancel
        </Button>
        <Button type="submit" disabled={isSubmitting}>
          Save the settings
        </Button>
      </div>
    </form>
  );
}

/** Settings of the model groups added here: the file's groups keep theirs in the file. */
export function GroupSettingsCard({ groups }: { groups: string[] }) {
  const { can } = useSession();
  const queryClient = useQueryClient();
  const [editing, setEditing] = useState<string | null>(null);
  const settings = useQuery({ queryKey: ["model-group-settings"], queryFn: () => data(api.GET("/admin/v1/model_group_settings")) });
  const configured = new Set(settings.data?.configured ?? []);
  const of = (name: string) => settings.data?.data.find((s) => s.name === name);
  const names = [...new Set(groups)].filter((g) => !configured.has(g)).sort();
  const done = () => {
    setEditing(null);
    void queryClient.invalidateQueries({ queryKey: ["model-group-settings"] });
    void queryClient.invalidateQueries({ queryKey: ["model-hub"] });
  };

  return (
    <Card>
      <CardHeader>
        <CardTitle>Groups added here</CardTitle>
        <CardDescription>
          What each is for and how the cache treats it. The configuration file&apos;s groups keep theirs in the file. To allow several groups with one name, add them to an{" "}
          <Link className="underline" href="/access-groups">
            access group
          </Link>
          .
        </CardDescription>
      </CardHeader>
      <CardContent>
        {settings.error && <ErrorState error={settings.error} retry={() => settings.refetch()} />}
        {settings.isPending && <Skeleton className="h-16" />}
        {settings.data && names.length === 0 && <p className="text-sm text-muted-foreground">No groups are added here yet, or each joins one of the file&apos;s.</p>}
        {settings.data && names.length > 0 && (
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>Group</TableHead>
                <TableHead>Description</TableHead>
                <TableHead>Cache</TableHead>
                <TableHead className="w-0" />
              </TableRow>
            </TableHeader>
            <TableBody>
              {names.map((name) => (
                <TableRow key={name} data-testid={`group-settings-${name}`}>
                  <TableCell className="font-mono text-xs">{name}</TableCell>
                  <TableCell className="max-w-md truncate">{of(name)?.description ?? <span className="text-muted-foreground">None</span>}</TableCell>
                  <TableCell>{cacheSummary(of(name))}</TableCell>
                  <TableCell>
                    {can("models:write") && (
                      <Button variant="ghost" size="sm" aria-label={`Settings of ${name}`} onClick={() => setEditing(name)}>
                        <SlidersHorizontalIcon /> Settings
                      </Button>
                    )}
                  </TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        )}
      </CardContent>
      <Dialog open={editing !== null} onOpenChange={(open) => !open && setEditing(null)}>
        {editing && (
          <DialogContent>
            <DialogHeader>
              <DialogTitle>Settings of {editing}</DialogTitle>
              <DialogDescription>Every instance uses them from the next request.</DialogDescription>
            </DialogHeader>
            <SettingsForm name={editing} current={of(editing)} onDone={done} />
          </DialogContent>
        )}
      </Dialog>
    </Card>
  );
}
