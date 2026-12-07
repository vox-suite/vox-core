CREATE FUNCTION vox_storage.require_delete_grant() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF OLD.deleted_at IS DISTINCT FROM NEW.deleted_at AND (
        current_setting('vox.storage_operation', true) IS DISTINCT FROM 'delete'
        OR NOT EXISTS (
            SELECT 1
            FROM vox_storage.bindings b
            WHERE b.tenant_id = OLD.tenant_id
              AND b.instance_id = OLD.instance_id
              AND b.module = TG_ARGV[0]
              AND b.active
              AND b.grants @> jsonb_build_array(
                  jsonb_build_object('resource', TG_ARGV[1], 'delete', true)
              )
        )
    ) THEN
        RAISE EXCEPTION 'storage deletion requires a delete grant' USING ERRCODE = '42501';
    END IF;
    RETURN NEW;
END
$$;

DO $$
DECLARE
    resource record;
BEGIN
    FOR resource IN SELECT id, module, name FROM vox_storage.resources LOOP
        EXECUTE format(
            'CREATE TRIGGER require_delete_grant BEFORE UPDATE OF deleted_at ON vox_storage.%I
             FOR EACH ROW EXECUTE FUNCTION vox_storage.require_delete_grant(%L, %L)',
            'r_' || replace(resource.id::text, '-', ''), resource.module, resource.name
        );
    END LOOP;
END
$$;
