INSERT INTO vox_storage.module_links
    (id, tenant_id, source_instance, source_module, source_export, target_module, target_input, source_resource)
SELECT gen_random_uuid(), tenant_id, instance_id, 'meetings', 'activity', 'timeline', 'activity', 'records'
FROM vox_storage.bindings
WHERE active AND module = 'meetings'
ON CONFLICT DO NOTHING;

INSERT INTO vox_storage.module_deliveries (link_id, change_id)
SELECT l.id, c.id
FROM vox_storage.module_links l
JOIN vox_storage.changes c ON (c.tenant_id, c.instance_id) = (l.tenant_id, l.source_instance)
JOIN vox_storage.resources r ON r.id = c.resource_id
WHERE l.source_module = 'meetings' AND l.source_export = 'activity'
    AND l.target_module = 'timeline' AND r.module = 'meetings' AND r.name = 'records'
ON CONFLICT DO NOTHING;
