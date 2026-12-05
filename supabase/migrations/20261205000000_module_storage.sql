CREATE SCHEMA vox_storage;

DO $$
BEGIN
    IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'vox_storage_runtime') THEN
        CREATE ROLE vox_storage_runtime NOLOGIN;
    END IF;
END $$;

REVOKE ALL ON SCHEMA vox_storage FROM PUBLIC;
GRANT USAGE ON SCHEMA vox_storage TO vox_storage_runtime;

CREATE TABLE vox_storage.resources (
    id uuid PRIMARY KEY,
    module text NOT NULL,
    name text NOT NULL,
    declaration jsonb NOT NULL,
    UNIQUE (module, name)
);

CREATE TABLE vox_storage.bindings (
    instance_id uuid PRIMARY KEY,
    tenant_id uuid NOT NULL,
    module text NOT NULL,
    grants jsonb NOT NULL,
    generation bigint NOT NULL DEFAULT 1,
    sync_fence bigint NOT NULL DEFAULT 0,
    active boolean NOT NULL DEFAULT true,
    UNIQUE (tenant_id, instance_id)
);

CREATE TABLE vox_storage.receipts (
    tenant_id uuid NOT NULL,
    instance_id uuid NOT NULL,
    resource_id uuid NOT NULL REFERENCES vox_storage.resources (id),
    operation_id uuid NOT NULL,
    fingerprint bytea NOT NULL,
    record_id uuid NOT NULL,
    revision bigint NOT NULL,
    PRIMARY KEY (tenant_id, instance_id, resource_id, operation_id),
    FOREIGN KEY (tenant_id, instance_id) REFERENCES vox_storage.bindings (tenant_id, instance_id)
);

CREATE TABLE vox_storage.changes (
    id uuid PRIMARY KEY,
    tenant_id uuid NOT NULL,
    instance_id uuid NOT NULL,
    resource_id uuid NOT NULL REFERENCES vox_storage.resources (id),
    record_id uuid NOT NULL,
    revision bigint NOT NULL,
    schema_version integer NOT NULL,
    kind text NOT NULL CHECK (kind IN ('created', 'updated', 'deleted')),
    UNIQUE (tenant_id, instance_id, resource_id, record_id, revision),
    FOREIGN KEY (tenant_id, instance_id) REFERENCES vox_storage.bindings (tenant_id, instance_id)
);

CREATE FUNCTION vox_storage.in_scope(row_tenant uuid, row_instance uuid) RETURNS boolean
LANGUAGE sql STABLE AS $$
    SELECT row_tenant = NULLIF(current_setting('vox.tenant_id', true), '')::uuid
       AND row_instance = NULLIF(current_setting('vox.instance_id', true), '')::uuid
$$;

ALTER TABLE vox_storage.bindings ENABLE ROW LEVEL SECURITY;
ALTER TABLE vox_storage.receipts ENABLE ROW LEVEL SECURITY;
ALTER TABLE vox_storage.changes ENABLE ROW LEVEL SECURITY;

CREATE POLICY storage_scope ON vox_storage.bindings TO vox_storage_runtime
    USING (vox_storage.in_scope(tenant_id, instance_id));
CREATE POLICY storage_scope ON vox_storage.receipts TO vox_storage_runtime
    USING (vox_storage.in_scope(tenant_id, instance_id));
CREATE POLICY storage_scope ON vox_storage.changes TO vox_storage_runtime
    USING (vox_storage.in_scope(tenant_id, instance_id));

GRANT SELECT ON vox_storage.resources, vox_storage.bindings TO vox_storage_runtime;
GRANT UPDATE (sync_fence) ON vox_storage.bindings TO vox_storage_runtime;
GRANT SELECT, INSERT ON vox_storage.receipts, vox_storage.changes TO vox_storage_runtime;
