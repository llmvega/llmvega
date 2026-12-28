"use client";

import { zodResolver } from "@hookform/resolvers/zod";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { LoaderCircleIcon } from "lucide-react";
import Link from "next/link";
import { useRouter, useSearchParams } from "next/navigation";
import { Suspense, useState } from "react";
import { useForm } from "react-hook-form";
import { z } from "zod";
import { described, Field } from "@/components/forms/field";
import { ErrorState } from "@/components/states";
import { Alert, AlertDescription } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Skeleton } from "@/components/ui/skeleton";
import { ApiError, api, data, setCsrfToken } from "@/lib/api/client";
import { dateTime } from "@/lib/format";
import { PasswordRules } from "@/components/forms/password-rules";
import { newPassword } from "@/lib/passwords";

const schema = z
  .object({ name: z.string().trim().max(200, "At most 200 characters."), password: newPassword, confirm: z.string() })
  .refine((v) => v.password === v.confirm, { path: ["confirm"], message: "The passwords do not match." });
type Values = z.infer<typeof schema>;

function Accept() {
  const token = useSearchParams().get("token") ?? "";
  const router = useRouter();
  const queryClient = useQueryClient();
  const [failure, setFailure] = useState<string | null>(null);
  const [accepting, setAccepting] = useState(false);

  const invitation = useQuery({
    queryKey: ["invitation", token],
    queryFn: () => data(api.GET("/auth/invitations/{token}", { params: { path: { token } } })),
    enabled: token !== "",
  });
  // Someone already signed in accepts it for the account they are signed in to.
  const session = useQuery({
    queryKey: ["session"],
    queryFn: () => data(api.GET("/auth/session")),
    retry: false,
  });
  const options = useQuery({ queryKey: ["sign-in-options"], queryFn: () => data(api.GET("/auth/providers")) });
  const form = useForm<Values>({ resolver: zodResolver(schema), defaultValues: { name: "", password: "", confirm: "" } });
  const { errors, isSubmitting } = form.formState;

  async function accept(body: { name?: string | null; password?: string | null }) {
    setFailure(null);
    try {
      if (session.data) setCsrfToken(session.data.csrf_token);
      const signedIn = await data(api.POST("/auth/invitations/{token}/accept", { params: { path: { token } }, body }));
      setCsrfToken(signedIn.csrf_token);
      queryClient.clear();
      router.replace("/");
    } catch (e) {
      setFailure(e instanceof Error ? e.message : "Could not accept the invitation.");
    }
  }

  if (!token) {
    return (
      <Alert variant="destructive">
        <AlertDescription>This link has no invitation token. Open the link from the invitation again.</AlertDescription>
      </Alert>
    );
  }
  if (invitation.isPending || session.isPending) return <Skeleton className="h-48" />;
  if (invitation.error) {
    const gone = invitation.error instanceof ApiError && invitation.error.isClientError;
    return gone ? (
      <Alert variant="destructive">
        <AlertDescription>This invitation is not valid: it may have expired, been used or been withdrawn.</AlertDescription>
      </Alert>
    ) : (
      <ErrorState error={invitation.error} retry={() => invitation.refetch()} />
    );
  }

  const inv = invitation.data;
  const summary = (
    <p className="text-sm text-muted-foreground">
      For <span className="font-medium text-foreground">{inv.email}</span>
      {inv.organization && (
        <>
          {" "}to join <span className="font-medium text-foreground">{inv.organization}</span>
        </>
      )}
      {inv.role && <> as {inv.role}</>}. It expires {dateTime(inv.expires_at)}.
    </p>
  );

  if (session.data) {
    return (
      <div className="grid gap-4">
        {summary}
        {failure && (
          <Alert variant="destructive">
            <AlertDescription>{failure}</AlertDescription>
          </Alert>
        )}
        <p className="text-sm">
          You are signed in as <span className="font-medium">{session.data.user.email}</span>. Accepting adds this to that account.
        </p>
        <Button
          disabled={accepting}
          onClick={async () => {
            setAccepting(true);
            await accept({});
            setAccepting(false);
          }}
        >
          {accepting && <LoaderCircleIcon className="animate-spin" />} Accept
        </Button>
      </div>
    );
  }

  // With passwords turned off, someone new signs in with single sign-on and comes back here.
  if (options.data && !options.data.password && options.data.oidc.length > 0) {
    const back = `/accept-invitation?token=${encodeURIComponent(token)}`;
    return (
      <div className="grid gap-4">
        {summary}
        <p className="text-sm">Sign in with single sign-on as {inv.email}, and you will come back here to accept.</p>
        <Button asChild>
          <Link href={`/login?return_to=${encodeURIComponent(back)}`}>Sign in to accept</Link>
        </Button>
      </div>
    );
  }

  return (
    <form className="grid gap-4" onSubmit={form.handleSubmit((v) => accept({ name: v.name || null, password: v.password }))} noValidate>
      {summary}
      {failure && (
        <Alert variant="destructive">
          <AlertDescription>{failure}</AlertDescription>
        </Alert>
      )}
      <Field id="name" label="Your name" hint="Optional." error={errors.name?.message}>
        <Input autoComplete="name" {...described("name", errors.name?.message, true)} {...form.register("name")} />
      </Field>
      <Field id="password" label="Choose a password" error={errors.password?.message}>
        <Input
          type="password"
          autoComplete="new-password"
          {...described("password", errors.password?.message)}
          aria-describedby={errors.password ? "password-error password-rules" : "password-rules"}
          {...form.register("password")}
        />
      </Field>
      <PasswordRules id="password-rules" password={form.watch("password")} email={inv.email} />
      <Field id="confirm" label="Confirm the password" error={errors.confirm?.message}>
        <Input type="password" autoComplete="new-password" {...described("confirm", errors.confirm?.message)} {...form.register("confirm")} />
      </Field>
      <Button type="submit" disabled={isSubmitting}>
        {isSubmitting && <LoaderCircleIcon className="animate-spin" />} Create the account
      </Button>
    </form>
  );
}

export default function AcceptInvitationPage() {
  return (
    <Card>
      <CardHeader>
        <CardTitle className="text-xl">Accept your invitation</CardTitle>
        <CardDescription>to a LLMVega gateway</CardDescription>
      </CardHeader>
      <CardContent>
        <Suspense>
          <Accept />
        </Suspense>
      </CardContent>
    </Card>
  );
}
