"use client";

import { PricingCard } from "@/components/models/pricing";
import { AdjustmentsCard } from "@/components/settings/adjustments";
import { BrandingCard } from "@/components/settings/branding";
import { Configuration, Mail, useEffectiveConfig } from "@/components/settings/configuration";
import { GroupBindings } from "@/components/settings/group-bindings";
import { SsoProviders } from "@/components/settings/sso";
import { TokenMappings } from "@/components/settings/token-mappings";
import { EmptyState, PageHeader } from "@/components/states";
import { useSession } from "@/lib/api/session";

export default function SettingsPage() {
  const { can, canAt } = useSession();
  const auditor = canAt("audit:read", { type: "instance" });
  const config = useEffectiveConfig(auditor);
  const sections = {
    branding: canAt("roles:read", { type: "instance" }),
    sso: canAt("roles:read", { type: "instance" }),
    groups: can("roles:read"),
    tokens: can("keys:read"),
    prices: canAt("models:read", { type: "instance" }),
    mail: canAt("alerts:read", { type: "instance" }) || auditor,
    config: auditor,
  };
  return (
    <>
      <PageHeader title="Settings" description="How the dashboard looks, how people sign in, what groups and tokens give them, prices, mail, and the configuration this gateway runs with." />
      {!Object.values(sections).some(Boolean) && <EmptyState title="Nothing here for you">These settings are for the gateway&apos;s administrators.</EmptyState>}
      {sections.branding && <BrandingCard />}
      {sections.sso && <SsoProviders />}
      {sections.groups && <GroupBindings />}
      {sections.tokens && <TokenMappings />}
      {sections.prices && (
        <div id="prices">
          <PricingCard />
        </div>
      )}
      {sections.prices && (
        <div id="discounts">
          <AdjustmentsCard />
        </div>
      )}
      {sections.mail && <Mail configured={config.data?.email_configured} />}
      {sections.config && <Configuration query={config} />}
    </>
  );
}
