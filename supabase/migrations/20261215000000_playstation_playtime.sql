UPDATE vox_storage.bindings b
SET grants = b.grants || '[{"resource":"playtime_history","read":true,"write":true,"delete":false}]'::jsonb
FROM vox_connectors.accounts a
WHERE (b.tenant_id, b.instance_id) = (a.tenant_id, a.instance_id)
  AND b.active AND b.module = 'playstation' AND a.provider = 'playstation'
  AND a.account_id <> 'import'
  AND NOT b.grants @> '[{"resource":"playtime_history"}]'::jsonb;

INSERT INTO vox_storage.module_links
    (id, tenant_id, source_instance, source_module, source_export, target_module, target_input, source_resource)
SELECT gen_random_uuid(), b.tenant_id, b.instance_id, 'playstation', 'playtime', 'timeline', 'activity', 'playtime_history'
FROM vox_storage.bindings b
JOIN vox_connectors.accounts a USING (tenant_id, instance_id)
WHERE b.active AND b.module = 'playstation' AND a.provider = 'playstation' AND a.account_id <> 'import'
ON CONFLICT DO NOTHING;
