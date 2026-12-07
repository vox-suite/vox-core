CREATE TABLE vox_storage.module_links (
    id uuid PRIMARY KEY,
    tenant_id uuid NOT NULL,
    source_instance uuid NOT NULL,
    source_module text NOT NULL,
    source_export text NOT NULL,
    source_resource text NOT NULL,
    target_module text NOT NULL,
    target_input text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    FOREIGN KEY (tenant_id, source_instance) REFERENCES vox_storage.bindings (tenant_id, instance_id),
    UNIQUE (tenant_id, source_instance, source_export, target_module, target_input)
);

CREATE TABLE vox_storage.module_deliveries (
    link_id uuid NOT NULL REFERENCES vox_storage.module_links (id) ON DELETE CASCADE,
    change_id uuid NOT NULL REFERENCES vox_storage.changes (id) ON DELETE CASCADE,
    delivered boolean NOT NULL DEFAULT false,
    retry_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (link_id, change_id)
);

CREATE INDEX module_links_source ON vox_storage.module_links (source_instance, source_resource);
CREATE INDEX module_deliveries_pending ON vox_storage.module_deliveries (retry_at, change_id, link_id)
    WHERE NOT delivered;

ALTER TABLE vox_storage.module_links ENABLE ROW LEVEL SECURITY;
ALTER TABLE vox_storage.module_deliveries ENABLE ROW LEVEL SECURITY;

CREATE POLICY module_link_source_scope ON vox_storage.module_links TO vox_storage_runtime
    USING (vox_storage.in_scope(tenant_id, source_instance));

CREATE POLICY enqueue_scoped_change ON vox_storage.module_deliveries FOR INSERT TO vox_storage_runtime
    WITH CHECK (NOT delivered AND EXISTS (
        SELECT 1 FROM vox_storage.module_links l
        JOIN vox_storage.changes c ON (c.tenant_id, c.instance_id) = (l.tenant_id, l.source_instance)
        JOIN vox_storage.resources r ON r.id = c.resource_id
        WHERE l.id = module_deliveries.link_id AND c.id = module_deliveries.change_id
          AND l.source_module = r.module AND l.source_resource = r.name
    ));

GRANT SELECT ON vox_storage.module_links TO vox_storage_runtime;
GRANT INSERT ON vox_storage.module_deliveries TO vox_storage_runtime;
