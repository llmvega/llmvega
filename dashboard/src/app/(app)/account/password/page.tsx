"use client";

import { zodResolver } from "@hookform/resolvers/zod";
import { useQuery } from "@tanstack/react-query";
import { LoaderCircleIcon } from "lucide-react";
import { useMemo, useState } from "react";
import { useForm } from "react-hook-form";
import { z } from "zod";
import { described, Field } from "@/components/forms/field";
import { PasswordRules } from "@/components/forms/password-rules";
import { PageHeader } from "@/components/states";
import { Alert, AlertDescription } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { api, data } from "@/lib/api/client";
import { useSession } from "@/lib/api/session";
import { newPasswordFor } from "@/lib/passwords";

function schemaFor(email: string) {
  return z
    .object({ current: z.string().max(256), password: newPasswordFor(email), confirm: z.string() })
    .refine((v) => v.password === v.confirm, { path: ["confirm"], message: "The passwords do not match." })
    .refine((v) => v.password !== v.current, { path: ["password"], message: "Choose a password you are not using now." });
}

type Values = z.infer<ReturnType<typeof schemaFor>>;

export default function ChangePasswordPage() {
  const { session } = useSession();
  const email = session.user.email;
  const options = useQuery({ queryKey: ["sign-in-options"], queryFn: () => data(api.GET("/auth/providers")) });
  const schema = useMemo(() => schemaFor(email), [email]);
  const [done, setDone] = useState(false);
  const [failure, setFailure] = useState<string | null>(null);
  const form = useForm<Values>({ resolver: zodResolver(schema), defaultValues: { current: "", password: "", confirm: "" } });
  const { errors, isSubmitting } = form.formState;
  const password = form.watch("password");
  // Someone who signed in through single sign-on may never have set a password.
  const viaSso = session.provider !== "password";

  async function onSubmit(values: Values) {
    setFailure(null);
    setDone(false);
    try {
      await data(api.POST("/auth/password", { body: { current_password: values.current || null, new_password: values.password } }));
      form.reset();
      setDone(true);
    } catch (e) {
      setFailure(e instanceof Error ? e.message : "Could not change the password.");
    }
  }

  return (
    <>
      <PageHeader title="Change password" description="The password you sign in to this dashboard with." />
      <Card className="max-w-xl">
        <CardHeader>
          <CardTitle>New password</CardTitle>
          <CardDescription>Changing it signs you out everywhere else; this browser stays signed in.</CardDescription>
        </CardHeader>
        <CardContent>
          {options.data && !options.data.password ? (
            <Alert>
              <AlertDescription>Password sign-in is turned off on this gateway. You sign in through single sign-on, so there is no password to change here.</AlertDescription>
            </Alert>
          ) : (
            <form className="grid gap-4" onSubmit={form.handleSubmit(onSubmit)} noValidate>
              {done && (
                <Alert>
                  <AlertDescription>Your password is changed.</AlertDescription>
                </Alert>
              )}
              {failure && (
                <Alert variant="destructive">
                  <AlertDescription>{failure}</AlertDescription>
                </Alert>
              )}
              <Field
                id="current"
                label="Current password"
                hint={viaSso ? "Leave this empty if you have never set a password." : undefined}
                error={errors.current?.message}
              >
                <Input type="password" autoComplete="current-password" {...described("current", errors.current?.message, viaSso)} {...form.register("current")} />
              </Field>
              <Field id="password" label="New password" error={errors.password?.message}>
                <Input
                  type="password"
                  autoComplete="new-password"
                  {...described("password", errors.password?.message)}
                  aria-describedby={errors.password ? "password-error password-rules" : "password-rules"}
                  {...form.register("password")}
                />
              </Field>
              <PasswordRules id="password-rules" password={password} email={email} />
              <Field id="confirm" label="Confirm the new password" error={errors.confirm?.message}>
                <Input type="password" autoComplete="new-password" {...described("confirm", errors.confirm?.message)} {...form.register("confirm")} />
              </Field>
              <div>
                <Button type="submit" disabled={isSubmitting}>
                  {isSubmitting && <LoaderCircleIcon className="animate-spin" />} Change the password
                </Button>
              </div>
            </form>
          )}
        </CardContent>
      </Card>
    </>
  );
}
