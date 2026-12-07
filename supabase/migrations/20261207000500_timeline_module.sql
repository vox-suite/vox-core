CREATE UNIQUE INDEX timeline_tenant_instance ON vox_storage.bindings (tenant_id)
    WHERE module = 'timeline' AND active;
