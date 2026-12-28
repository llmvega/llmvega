"use client";

import { zodResolver } from "@hookform/resolvers/zod";
import { LoaderCircleIcon } from "lucide-react";
import Link from "next/link";
import { useState } from "react";
import { useForm } from "react-hook-form";
import { z } from "zod";
import { described, Field } from "@/components/forms/field";
import { Alert, AlertDescription } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { api, data } from "@/lib/api/client";

const schema = z.object({ email: z.string().trim().email("Enter a valid email address.") });

export default function ForgotPasswordPage() {
  const [sent, setSent] = useState(false);
  const [failure, setFailure] = useState<string | null>(null);
  const form = useForm<z.infer<typeof schema>>({ resolver: zodResolver(schema), defaultValues: { email: "" } });
  const { errors, isSubmitting } = form.formState;

  async function onSubmit(values: z.infer<typeof schema>) {
    setFailure(null);
    try {
      await data(api.POST("/auth/password/forgot", { body: values }));
      setSent(true);
    } catch (e) {
      setFailure(e instanceof Error ? e.message : "Could not send the email.");
    }
  }

  return (
    <Card>
      <CardHeader>
        <CardTitle className="text-xl">Reset your password</CardTitle>
        <CardDescription>We will email you a link to set a new one.</CardDescription>
      </CardHeader>
      <CardContent className="grid gap-4">
        {sent ? (
          <Alert>
            <AlertDescription>
              If an account uses that address, an email with a link is on its way. The link works once and expires.
            </AlertDescription>
          </Alert>
        ) : (
          <form className="grid gap-4" onSubmit={form.handleSubmit(onSubmit)} noValidate>
            {failure && (
              <Alert variant="destructive">
                <AlertDescription>{failure}</AlertDescription>
              </Alert>
            )}
            <Field id="email" label="Email" error={errors.email?.message}>
              <Input type="email" autoComplete="email" autoFocus {...described("email", errors.email?.message)} {...form.register("email")} />
            </Field>
            <Button type="submit" disabled={isSubmitting}>
              {isSubmitting && <LoaderCircleIcon className="animate-spin" />} Send the link
            </Button>
          </form>
        )}
        <Link href="/login" className="text-center text-sm text-muted-foreground underline-offset-4 hover:underline">
          Back to sign in
        </Link>
      </CardContent>
    </Card>
  );
}
