import { api, data, type Schemas } from "./api/client";

export type DeploymentHealth = Schemas["DeploymentHealth"];
export type InstanceStatus = Schemas["InstanceStatus"];

export async function deploymentsHealth(): Promise<DeploymentHealth[]> {
  return (await data(api.GET("/admin/v1/deployments/health"))).data;
}

export type DeploymentState = "healthy" | "degraded" | "down" | "unchecked";

/** Down when its breaker is open or its last check failed; degraded while it is being probed. */
export function stateOf(d: DeploymentHealth): DeploymentState {
  if (d.breaker === "open" || d.health?.healthy === false) return "down";
  if (d.breaker === "half_open") return "degraded";
  return d.health ? "healthy" : "unchecked";
}
