import { useQuery } from "@tanstack/react-query";
import { api, data } from "./api/client";

/** The organizations the person can see, for pickers and names (the first 200). */
export function useOrganizations(enabled = true) {
  return useQuery({
    queryKey: ["organizations", "all"],
    queryFn: () => data(api.GET("/admin/v1/organizations", { params: { query: { limit: "200" } } })),
    enabled,
    retry: false,
  });
}
