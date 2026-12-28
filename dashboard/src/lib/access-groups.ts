// Access groups: models given a name together, to allow and limit as one; and MCP servers, granted
// together by granting `group:<id>`.

export interface GroupForm {
  name: string;
  description: string;
  models: string[];
  /** MCP servers, by name. */
  mcpServers: string[];
  /** An organization's id, or `shared`. */
  owner: string;
}

/** What is wrong with a group as typed, by field. */
export function groupProblems(f: GroupForm): Partial<Record<keyof GroupForm, string>> {
  const out: Partial<Record<keyof GroupForm, string>> = {};
  const name = f.name.trim();
  if (!name) out.name = "Name the group.";
  else if (name.length > 200) out.name = "At most 200 characters.";
  if (f.models.some((m) => m.startsWith("group:"))) out.models = "A group cannot contain another group.";
  else if (new Set(f.models).size !== f.models.length) out.models = "Each model once.";
  if (new Set(f.mcpServers).size !== f.mcpServers.length) out.mcpServers = "Each server once.";
  if (!f.owner) out.owner = "Choose the organization it belongs to.";
  return out;
}
