-- Discounts and margins an operator sets while running, per provider or `*` for the rest. Each one
-- set here takes the place of the configuration file's for the same provider.

CREATE TABLE price_adjustments (
    provider    text PRIMARY KEY,
    discount    numeric(12, 10) CHECK (discount IS NULL OR (discount >= 0 AND discount <= 1)),
    margin      numeric(14, 10) CHECK (margin IS NULL OR (margin >= 0 AND margin <= 100)),
    created_by  text NOT NULL,
    created_at  timestamptz NOT NULL DEFAULT now(),
    updated_at  timestamptz NOT NULL DEFAULT now(),
    CHECK (discount IS NOT NULL OR margin IS NOT NULL)
);

ALTER TABLE price_adjustments ENABLE ROW LEVEL SECURITY;
ALTER TABLE price_adjustments FORCE ROW LEVEL SECURITY;
CREATE POLICY instance_all ON price_adjustments USING (lv_scope_all());
