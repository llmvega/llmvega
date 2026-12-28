-- What a tool call costs (GW-38): any of a server's tools, or one in particular.
ALTER TABLE mcp_servers
    ADD COLUMN cost_per_call numeric CHECK (cost_per_call >= 0),
    ADD COLUMN tool_costs jsonb NOT NULL DEFAULT '{}'::jsonb;
