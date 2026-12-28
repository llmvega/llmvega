-- Vector stores (/v1/vector_stores): files cut into chunks, each embedded and searched by how near
-- a query's embedding is. A store is bound to its owner as files are. Embeddings need pgvector:
-- the chunks table is made when the extension can be, now or when the gateway next starts.

CREATE TABLE vector_stores (
    id                  text PRIMARY KEY,                -- vs_lv_<random>
    key_id              uuid REFERENCES api_keys (id) ON DELETE CASCADE,
    user_id             uuid REFERENCES users (id) ON DELETE CASCADE,
    team_id             uuid REFERENCES teams (id) ON DELETE CASCADE,
    project_id          uuid REFERENCES projects (id) ON DELETE CASCADE,
    organization_id     uuid REFERENCES organizations (id) ON DELETE CASCADE,
    name                text,
    embedding_model     text NOT NULL,
    dimensions          integer CHECK (dimensions > 0),
    metadata            jsonb,
    chunk_size          integer NOT NULL CHECK (chunk_size BETWEEN 100 AND 4096),
    chunk_overlap       integer NOT NULL CHECK (chunk_overlap >= 0 AND chunk_overlap * 2 <= chunk_size),
    expires_after_days  integer CHECK (expires_after_days BETWEEN 1 AND 365),
    expires_at          timestamptz,
    last_active_at      timestamptz NOT NULL DEFAULT now(),
    created_at          timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX vector_stores_key_idx ON vector_stores (key_id, created_at DESC);
CREATE INDEX vector_stores_expiry_idx ON vector_stores (expires_at) WHERE expires_at IS NOT NULL;

ALTER TABLE vector_stores ENABLE ROW LEVEL SECURITY;
ALTER TABLE vector_stores FORCE ROW LEVEL SECURITY;
CREATE POLICY owner_all ON vector_stores
    USING (
        lv_scope_all()
        OR key_id = lv_scope_key()
        OR project_id = ANY (lv_scope_ids('lv.scope_projects'))
        OR (project_id IS NULL AND team_id = ANY (lv_scope_ids('lv.scope_teams')))
        OR (project_id IS NULL AND team_id IS NULL AND user_id = lv_scope_user())
    );

CREATE TABLE vector_store_files (
    vector_store_id  text NOT NULL REFERENCES vector_stores (id) ON DELETE CASCADE,
    file_id          text NOT NULL,
    filename         text NOT NULL,
    status           text NOT NULL CHECK (status IN ('in_progress', 'completed', 'failed', 'cancelled')),
    last_error       jsonb,
    attributes       jsonb,
    chunk_size       integer NOT NULL,
    chunk_overlap    integer NOT NULL,
    usage_bytes      bigint NOT NULL DEFAULT 0,
    chunks           integer NOT NULL DEFAULT 0,
    created_at       timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (vector_store_id, file_id)
);

ALTER TABLE vector_store_files ENABLE ROW LEVEL SECURITY;
ALTER TABLE vector_store_files FORCE ROW LEVEL SECURITY;
CREATE POLICY through_store ON vector_store_files
    USING (EXISTS (SELECT 1 FROM vector_stores s WHERE s.id = vector_store_id));

-- Makes the chunks table once pgvector can be used. Answers whether embeddings can be kept.
CREATE FUNCTION lv_enable_vectors() RETURNS boolean LANGUAGE plpgsql AS $$
BEGIN
    -- Two gateways starting at once make it once.
    PERFORM pg_advisory_xact_lock(hashtext('lv_enable_vectors'));
    IF to_regclass('vector_store_chunks') IS NOT NULL THEN
        RETURN true;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_available_extensions WHERE name = 'vector') THEN
        RETURN false;
    END IF;
    BEGIN
        CREATE EXTENSION IF NOT EXISTS vector;
    EXCEPTION WHEN insufficient_privilege THEN
        RAISE WARNING 'pgvector is installed but this role cannot enable it: run CREATE EXTENSION vector';
        RETURN false;
    END;
    EXECUTE $ddl$
        CREATE TABLE vector_store_chunks (
            vector_store_id  text NOT NULL,
            file_id          text NOT NULL,
            seq              integer NOT NULL,
            content          text NOT NULL,
            attributes       jsonb,
            embedding        vector NOT NULL,
            PRIMARY KEY (vector_store_id, file_id, seq),
            FOREIGN KEY (vector_store_id, file_id) REFERENCES vector_store_files (vector_store_id, file_id) ON DELETE CASCADE
        )
    $ddl$;
    EXECUTE 'ALTER TABLE vector_store_chunks ENABLE ROW LEVEL SECURITY';
    EXECUTE 'ALTER TABLE vector_store_chunks FORCE ROW LEVEL SECURITY';
    EXECUTE 'CREATE POLICY through_store ON vector_store_chunks USING (EXISTS (SELECT 1 FROM vector_stores s WHERE s.id = vector_store_id))';
    RETURN true;
END
$$;

SELECT lv_enable_vectors();
