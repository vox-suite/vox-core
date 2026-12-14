CREATE FUNCTION vox_storage.prepare_resource_read(
    request_tenant uuid,
    request_instance uuid,
    request_module text,
    request_generation bigint,
    request_resource text
) RETURNS TABLE (binding_grants jsonb, resource_id uuid)
LANGUAGE plpgsql VOLATILE SECURITY INVOKER SET search_path = pg_catalog AS $$
BEGIN
    PERFORM set_config('vox.tenant_id', request_tenant::text, true),
            set_config('vox.instance_id', request_instance::text, true);

    SELECT binding.grants INTO binding_grants
    FROM vox_storage.bindings AS binding
    WHERE binding.tenant_id = request_tenant AND binding.instance_id = request_instance
      AND binding.module = request_module AND binding.active
      AND binding.generation = request_generation
    FOR SHARE;

    IF NOT FOUND THEN
        RETURN;
    END IF;

    -- Match the storage lock order and resolve the resource after taking its lock.
    PERFORM pg_advisory_xact_lock_shared(hashtextextended(
        'vox_storage:' || request_module || ':' || request_resource, 0
    ));
    SELECT resource.id INTO resource_id
    FROM vox_storage.resources AS resource
    WHERE resource.module = request_module AND resource.name = request_resource;
    RETURN NEXT;
END;
$$;

REVOKE ALL ON FUNCTION vox_storage.prepare_resource_read(uuid, uuid, text, bigint, text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION vox_storage.prepare_resource_read(uuid, uuid, text, bigint, text) TO vox_storage_runtime;
