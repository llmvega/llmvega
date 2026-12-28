"use client";

import { zodResolver } from "@hookform/resolvers/zod";
import { LoaderCircleIcon } from "lucide-react";
import Link from "next/link";
import { useSearchParams } from "next/navigation";
import { Suspense, useState } from "react";
import { useForm } from "react-hook-form";
import type { z } from "zod";
import { described, Field } from "@/components/forms/field";
import { PasswordRules } from "@/components/forms/password-rules";
import { Alert, AlertDescription } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { api, data } from "@/lib/api/client";
import { passwordPair } from "@/lib/passwords";

type Values = z.infer<typeof passwordPair>;

function ResetForm() {
  const token = useSearchParams().get("token") ?? "";
  const [done, setDone] = useState(false);
  const [failure, setFailure] = useState<string | null>(null);
  const form = useForm<Values>({ resolver: zodResolver(passwordPair), defaultValues: { password: "", confirm: "" } });
  const { errors, isSubmitting } = form.formState;

  async function onSubmit(values: Values) {
    setFailure(null);
    try {
      await data(api.POST("/auth/password/reset", { body: { token, new_password: values.password } }));
      setDone(true);
    } catch (e) {
      setFailure(e instanceof Error ? e.message : "Could not set the password.");
    }
  }

  if (!token) {
    return (
      <Alert variant="destructive">
        <AlertDescription>This link has no reset token. Open the link from the email again.</AlertDescription>
      </Alert>
    );
  }
  if (done) {
    return (
      <div className="grid gap-4">
        <Alert>
          <AlertDescription>Your password is set. Sign in with it now.</AlertDescription>
        </Alert>
        <Button asChild>
          <Link href="/login">Sign in</Link>
        </Button>
      </div>
    );
  }
  return (
    <form className="grid gap-4" onSubmit={form.handleSubmit(onSubmit)} noValidate>
      {failure && (
        <Alert variant="destructive">
          <AlertDescription>{failure}</AlertDescription>
        </Alert>
      )}
      <Field id="password" label="New password" error={errors.password?.message}>
        <Input
          type="password"
          autoComplete="new-password"
          autoFocus
          {...described("password", errors.password?.message)}
          aria-describedby={errors.password ? "password-error password-rules" : "password-rules"}
          {...form.register("password")}
        />
      </Field>
      <PasswordRules id="password-rules" password={form.watch("password")} />
      <Field id="confirm" label="Confirm the password" error={errors.confirm?.message}>
        <Input type="password" autoComplete="new-password" {...described("confirm", errors.confirm?.message)} {...form.register("confirm")} />
      </Field>
      <Button type="submit" disabled={isSubmitting}>
        {isSubmitting && <LoaderCircleIcon className="animate-spin" />} Set the password
      </Button>
    </form>
  );
}

export default function ResetPasswordPage() {
  return (
    <Card>
      <CardHeader>
        <CardTitle className="text-xl">Choose a new password</CardTitle>
        <CardDescription>Setting it signs you out everywhere you are signed in.</CardDescription>
      </CardHeader>
      <CardContent>
        <Suspense>
          <ResetForm />
        </Suspense>
      </CardContent>
    </Card>
  );
}
