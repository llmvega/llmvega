-- How the dashboard looks for this instance: a name, a logo and a colour, shown on the sign-in page
-- before anyone signs in. One row for the instance. Nothing here is secret.

CREATE TABLE branding (
    id          smallint PRIMARY KEY DEFAULT 1 CHECK (id = 1),
    settings    jsonb NOT NULL,
    updated_by  text NOT NULL,
    updated_at  timestamptz NOT NULL DEFAULT now()
);

ALTER TABLE branding ENABLE ROW LEVEL SECURITY;
ALTER TABLE branding FORCE ROW LEVEL SECURITY;
CREATE POLICY instance_all ON branding USING (lv_scope_all());
