-- Prices an operator sets between releases, on top of the catalog shipped with each one. Instance-wide
-- configuration rather than tenant data, so readable by anyone scoped and changed only at instance level.

CREATE TABLE price_overrides (
    provider    text NOT NULL,
    model       text NOT NULL,
    prices      jsonb NOT NULL,      -- field name -> price as a decimal string, never a float
    created_by  text NOT NULL,
    created_at  timestamptz NOT NULL DEFAULT now(),
    updated_at  timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (provider, model)
);

ALTER TABLE price_overrides ENABLE ROW LEVEL SECURITY;
ALTER TABLE price_overrides FORCE ROW LEVEL SECURITY;
CREATE POLICY instance_all ON price_overrides USING (lv_scope_all());
