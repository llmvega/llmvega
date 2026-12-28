import { forwardWithoutSession } from "@/lib/proxy";

// The model API, for the playground: called with a key, never with the session.
export const dynamic = "force-dynamic";
export const runtime = "nodejs";

export const GET = forwardWithoutSession;
export const POST = forwardWithoutSession;
export const DELETE = forwardWithoutSession;
export const OPTIONS = forwardWithoutSession;
