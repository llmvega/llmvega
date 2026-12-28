"use client";

import { zodResolver } from "@hookform/resolvers/zod";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { KeyRoundIcon, LoaderCircleIcon } from "lucide-react";
import Link from "next/link";
import { useRouter, useSearchParams } from "next/navigation";
import { useState } from "react";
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
import { safeReturnTo } from "@/lib/navigation";

const schema = z.object({
  email: z.string().trim().min(1, "Enter your email address.").email("Enter a valid email address."),
  password: z.string().min(1, "Enter your password."),
});
type Values = z.infer<typeof schema>;

export function LoginForm() {
  const router = useRouter();
  const params = useSearchParams();
  const returnTo = safeReturnTo(params.get("return_to"));
  const queryClient = useQueryClient();
  const [failure, setFailure] = useState<string | null>(null);

  const options = useQuery({ queryKey: ["sign-in-options"], queryFn: () => data(api.GET("/auth/providers")) });
  const form = useForm<Values>({ resolver: zodResolver(schema), defaultValues: { email: "", password: "" } });
  const { errors, isSubmitting } = form.formState;

  async function onSubmit(values: Values) {
    setFailure(null);
    try {
      const signedIn = await data(api.POST("/auth/login", { body: values }));
      setCsrfToken(signedIn.csrf_token);
      queryClient.clear();
      router.replace(returnTo);
    } catch (e) {
      if (e instanceof ApiError && e.status === 401) setFailure("The email or password is wrong.");
      else if (e instanceof ApiError && e.status === 429) setFailure("Too many failed attempts. Wait a while and try again.");
      else setFailure(e instanceof Error ? e.message : "Could not sign in.");
      form.setValue("password", "");
    }
  }

  const ssoError = params.get("error");

  return (
    <Card>
      <CardHeader>
        <CardTitle className="text-xl">Sign in</CardTitle>
        <CardDescription>to manage this LLMVega gateway</CardDescription>
      </CardHeader>
      <CardContent className="grid gap-4">
        {ssoError && (
          <Alert variant="destructive">
            <AlertDescription>Single sign-on did not complete. Try again, or ask an administrator.</AlertDescription>
          </Alert>
        )}
        {options.isPending && <Skeleton className="h-40" />}
        {options.error && <ErrorState error={options.error} retry={() => options.refetch()} />}
        {options.data && (
          <>
            {options.data.oidc.length > 0 && (
              <div className="grid gap-2">
                {options.data.oidc.map((id) => (
                  <Button key={id} variant="outline" asChild>
                    {/* A full navigation: the gateway redirects to the provider. */}
                    <a href={`/auth/sso/${encodeURIComponent(id)}/start?return_to=${encodeURIComponent(returnTo)}`}>
                      <KeyRoundIcon /> Continue with {id}
                    </a>
                  </Button>
                ))}
              </div>
            )}
            {options.data.oidc.length > 0 && options.data.password && (
              <div className="flex items-center gap-3 text-xs text-muted-foreground">
                <span className="h-px flex-1 bg-border" /> or <span className="h-px flex-1 bg-border" />
              </div>
            )}
            {options.data.password ? (
              <form className="grid gap-4" onSubmit={form.handleSubmit(onSubmit)} noValidate>
                {failure && (
                  <Alert variant="destructive">
                    <AlertDescription>{failure}</AlertDescription>
                  </Alert>
                )}
                <Field id="email" label="Email" error={errors.email?.message}>
                  <Input type="email" autoComplete="username" autoFocus {...described("email", errors.email?.message)} {...form.register("email")} />
                </Field>
                <Field id="password" label="Password" error={errors.password?.message}>
                  <Input type="password" autoComplete="current-password" {...described("password", errors.password?.message)} {...form.register("password")} />
                </Field>
                <Button type="submit" disabled={isSubmitting}>
                  {isSubmitting && <LoaderCircleIcon className="animate-spin" />} Sign in
                </Button>
                {options.data.forgot_password && (
                  <Link href="/forgot-password" className="text-center text-sm text-muted-foreground underline-offset-4 hover:underline">
                    Forgot your password?
                  </Link>
                )}
              </form>
            ) : (
              options.data.oidc.length === 0 && (
                <Alert>
                  <AlertDescription>
                    Signing in needs a database and a sign-on provider or passwords. Ask whoever runs this gateway.
                  </AlertDescription>
                </Alert>
              )
            )}
          </>
        )}
      </CardContent>
    </Card>
  );
}
