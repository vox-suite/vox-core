-- The binding lock, transaction-local RLS settings and task scan share one statement.
CREATE FUNCTION vox_storage.list_tasks_v3(
    request_tenant uuid, request_instance uuid, request_generation bigint
) RETURNS TABLE (
    id uuid, f_title text, f_state text, f_due timestamptz,
    f_origin text, f_meeting text, f_estimate text, created_at timestamptz, f_description text, f_checklist text, provider_key text
)
LANGUAGE plpgsql VOLATILE SECURITY INVOKER SET search_path = pg_catalog AS $$
DECLARE
    grants jsonb;
    resource uuid;
BEGIN
    SELECT binding_grants, resource_id INTO grants, resource
    FROM vox_storage.prepare_resource_read(
        request_tenant, request_instance, 'tasks', request_generation, 'items'
    );

    IF NOT FOUND OR NOT (grants @> '[{"resource":"items","read":true}]'::jsonb) THEN
        -- A null primary key distinguishes a denied read from an empty task list.
        RETURN NEXT;
        RETURN;
    END IF;

    RETURN QUERY EXECUTE format(
        'SELECT id, f_title, f_state, f_due, f_origin, f_meeting, f_estimate, created_at, f_description, f_checklist, provider_key
         FROM vox_storage.%I
         WHERE tenant_id = $1 AND instance_id = $2 AND deleted_at IS NULL
         ORDER BY f_due, id',
        'r_' || replace(resource::text, '-', '')
    ) USING request_tenant, request_instance;
END;
$$;

REVOKE ALL ON FUNCTION vox_storage.list_tasks_v3(uuid, uuid, bigint) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION vox_storage.list_tasks_v3(uuid, uuid, bigint) TO vox_storage_runtime;
