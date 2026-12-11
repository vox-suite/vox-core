-- An older delivery could acknowledge a cancellation while retaining its Timeline entry.
-- Requeue the current revision of those sources for each of their Timeline subscriptions.
DO $$
DECLARE
    calendar_resource uuid;
BEGIN
    SELECT id INTO calendar_resource FROM vox_storage.resources
    WHERE module = 'google_calendar' AND name = 'events';
    IF calendar_resource IS NULL THEN
        RETURN;
    END IF;
    EXECUTE format(
        'UPDATE vox_storage.module_deliveries d
         SET delivered = false, retry_at = now()
         FROM vox_storage.module_links l
         JOIN vox_storage.%I e
             ON (e.tenant_id, e.instance_id) = (l.tenant_id, l.source_instance)
         JOIN vox_storage.changes c
             ON (c.tenant_id, c.instance_id, c.record_id, c.revision) =
                 (e.tenant_id, e.instance_id, e.id, e.revision)
         WHERE l.source_module = ''google_calendar'' AND l.source_resource = ''events''
             AND l.source_export = ''activity'' AND l.target_module = ''timeline''
             AND l.target_input = ''activity'' AND e.f_status = ''cancelled''
             AND e.deleted_at IS NULL AND c.resource_id = $1
             AND (d.link_id, d.change_id) = (l.id, c.id) AND d.delivered',
        'r_' || replace(calendar_resource::text, '-', '')
    ) USING calendar_resource;
END
$$;
