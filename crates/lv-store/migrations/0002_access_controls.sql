-- Per-key request controls, end customers, and the permissions that manage them.

ALTER TABLE api_keys
    ADD COLUMN allowed_ips     text[] NOT NULL DEFAULT '{}',   -- CIDRs; empty means any address
    ADD COLUMN enforced_params text[] NOT NULL DEFAULT '{}';   -- dotted paths every request must carry

-- The end users of a tenant's application, identified by the tenant's own id.
CREATE TABLE customers (
    id               uuid PRIMARY KEY,
    organization_id  uuid REFERENCES organizations (id) ON DELETE RESTRICT,  -- NULL: keys outside any organization
    external_id      text NOT NULL,
    name             text,
    models           text[] NOT NULL DEFAULT '{}',
    blocked          boolean NOT NULL DEFAULT false,
    metadata         jsonb NOT NULL DEFAULT '{}',
    created_at       timestamptz NOT NULL DEFAULT now(),
    updated_at       timestamptz NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX customers_key
    ON customers (coalesce(organization_id, '00000000-0000-0000-0000-000000000000'), external_id);

UPDATE roles SET permissions = permissions || ARRAY['customers:read', 'customers:write'] WHERE id = 'admin';
UPDATE roles SET permissions = permissions || ARRAY['customers:read'] WHERE id = 'viewer';
