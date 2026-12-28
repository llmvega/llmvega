import { forwardWithoutSession } from "@/lib/proxy";

// What the gateway serves to anyone, such as the public model hub.
export const dynamic = "force-dynamic";
export const runtime = "nodejs";

export const GET = forwardWithoutSession;
