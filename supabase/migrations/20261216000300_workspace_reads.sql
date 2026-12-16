-- The scoped reads run as the runtime role, with binding and resource locks
-- held through the scan. A rejected binding raises even for an empty page.
CREATE FUNCTION vox_storage.workspace_table(
    owner_id uuid, binding_id uuid, binding_generation bigint, module_name text, resource_name text
) RETURNS text LANGUAGE plpgsql VOLATILE SECURITY INVOKER SET search_path = pg_catalog AS $$
DECLARE
    resource uuid;
BEGIN
    SELECT resource_id INTO resource
    FROM vox_storage.prepare_resource_read(owner_id, binding_id, module_name, binding_generation, resource_name)
    WHERE binding_grants @> jsonb_build_array(jsonb_build_object('resource', resource_name, 'read', true));
    IF resource IS NULL THEN
        RAISE insufficient_privilege;
    END IF;
    RETURN 'r_' || replace(resource::text, '-', '');
END;
$$;

CREATE FUNCTION vox_storage.meeting_page(
    owner_id uuid, binding_id uuid, binding_generation bigint, page_size bigint, page_offset bigint, term text
) RETURNS TABLE (listing text, has_recap boolean)
LANGUAGE plpgsql VOLATILE SECURITY INVOKER SET search_path = pg_catalog AS $$
BEGIN
    RETURN QUERY EXECUTE format($query$
        SELECT f_listing, f_summary <> ''
        FROM vox_storage.%I WHERE tenant_id=$1 AND instance_id=$2 AND deleted_at IS NULL
          AND ($5::text IS NULL OR strpos(lower(f_listing::jsonb ->> 'title'), lower($5)) > 0)
        ORDER BY f_created DESC, id DESC LIMIT $3 OFFSET $4
    $query$, vox_storage.workspace_table(owner_id, binding_id, binding_generation, 'meetings', 'records'))
    USING owner_id, binding_id, page_size, page_offset, term;
END;
$$;

CREATE FUNCTION vox_storage.meeting_snapshot(
    owner_id uuid, binding_id uuid, binding_generation bigint, meeting_key text
) RETURNS TABLE (id uuid, f_snapshot text)
LANGUAGE plpgsql VOLATILE SECURITY INVOKER SET search_path = pg_catalog AS $$
BEGIN
    RETURN QUERY EXECUTE format($query$
        SELECT id, f_snapshot FROM vox_storage.%I
        WHERE tenant_id=$1 AND instance_id=$2 AND deleted_at IS NULL AND provider_key=$3
    $query$, vox_storage.workspace_table(owner_id, binding_id, binding_generation, 'meetings', 'records'))
    USING owner_id, binding_id, meeting_key;
END;
$$;

CREATE FUNCTION vox_storage.timeline_page(
    owner_id uuid, binding_id uuid, binding_generation bigint, links jsonb,
    from_time timestamptz, until_time timestamptz, before_time timestamptz, before_id uuid,
    term text, spending boolean, merchant text, category text, source_name text, page_size bigint
) RETURNS TABLE (
    id uuid, revision bigint, created_at timestamptz, updated_at timestamptz, f_title text,
    f_summary text, f_occurred_at timestamptz, f_ended_at timestamptz, f_time_precision text,
    f_source_timezone text, f_content_json text, f_input_link uuid, f_source_module text, f_source_record uuid
) LANGUAGE plpgsql VOLATILE SECURITY INVOKER SET search_path = pg_catalog AS $$
BEGIN
    RETURN QUERY EXECUTE format($query$
        SELECT id, revision, created_at, updated_at, f_title, f_summary, f_occurred_at,
               f_ended_at, f_time_precision, f_source_timezone, f_content_json, f_input_link,
               f_source_module, f_source_record
        FROM vox_storage.%I
        WHERE tenant_id=$1 AND instance_id=$2 AND deleted_at IS NULL
          AND f_source_withdrawn IS NOT TRUE AND (f_input_link IS NULL OR $3::jsonb ? f_input_link::text)
          AND ($4::timestamptz IS NULL OR f_occurred_at >= $4)
          AND ($5::timestamptz IS NULL OR f_occurred_at < $5)
          AND ($6::timestamptz IS NULL OR (f_occurred_at, id) < ($6, $7::uuid))
          AND ($8::text IS NULL OR strpos(lower(concat_ws(' ', f_title, f_summary, f_content_json)), lower($8)) > 0)
          AND (NOT $9::bool OR f_content_json::jsonb ? 'amount')
          AND ($10::text IS NULL OR lower(f_content_json::jsonb ->> 'merchant') = lower($10))
          AND ($11::text IS NULL OR lower(f_content_json::jsonb ->> 'category') = lower($11))
          AND ($12::text IS NULL OR COALESCE(f_source_module, 'timeline') = $12)
        ORDER BY f_occurred_at DESC, id DESC LIMIT $13
    $query$, vox_storage.workspace_table(owner_id, binding_id, binding_generation, 'timeline', 'events'))
    USING owner_id, binding_id, links, from_time, until_time, before_time, before_id,
          term, spending, merchant, category, source_name, page_size;
END;
$$;

CREATE FUNCTION vox_storage.timeline_days(
    owner_id uuid, binding_id uuid, binding_generation bigint, links jsonb,
    from_time timestamptz, until_time timestamptz, zone text
) RETURNS TABLE (day text, count bigint, rev text, global_revision bigint)
LANGUAGE plpgsql VOLATILE SECURITY INVOKER SET search_path = pg_catalog AS $$
DECLARE
    resource text := vox_storage.workspace_table(owner_id, binding_id, binding_generation, 'timeline', 'events');
BEGIN
    IF NOT EXISTS (SELECT FROM pg_timezone_names WHERE name = zone) THEN
        RAISE invalid_parameter_value;
    END IF;
    RETURN QUERY EXECUTE format($query$
        SELECT days.*, COALESCE((extract(epoch FROM latest.recorded_at) * 1000000)::bigint, 0)
        FROM (SELECT 1) base
        LEFT JOIN (
            SELECT recorded_at FROM vox_storage.changes
            WHERE tenant_id=$1 AND instance_id=$2 AND recorded_at IS NOT NULL
            ORDER BY recorded_at DESC LIMIT 1
        ) latest ON true
        LEFT JOIN (
            SELECT (f_occurred_at AT TIME ZONE $6)::date::text AS day, count(*),
                   md5(string_agg(id::text || ':' || revision::text, ',' ORDER BY id))
            FROM vox_storage.%I
            WHERE tenant_id=$1 AND instance_id=$2 AND deleted_at IS NULL
              AND f_source_withdrawn IS NOT TRUE AND (f_input_link IS NULL OR $3::jsonb ? f_input_link::text)
              AND f_occurred_at >= $4 AND f_occurred_at < $5
            GROUP BY 1
        ) days ON true ORDER BY days.day
    $query$, resource) USING owner_id, binding_id, links, from_time, until_time, zone;
END;
$$;
REVOKE ALL ON FUNCTION vox_storage.workspace_table FROM PUBLIC;
GRANT EXECUTE ON FUNCTION vox_storage.workspace_table TO vox_storage_runtime;
REVOKE ALL ON FUNCTION vox_storage.meeting_page FROM PUBLIC;
GRANT EXECUTE ON FUNCTION vox_storage.meeting_page TO vox_storage_runtime;
REVOKE ALL ON FUNCTION vox_storage.meeting_snapshot FROM PUBLIC;
GRANT EXECUTE ON FUNCTION vox_storage.meeting_snapshot TO vox_storage_runtime;
REVOKE ALL ON FUNCTION vox_storage.timeline_page FROM PUBLIC;
GRANT EXECUTE ON FUNCTION vox_storage.timeline_page TO vox_storage_runtime;
REVOKE ALL ON FUNCTION vox_storage.timeline_days FROM PUBLIC;
GRANT EXECUTE ON FUNCTION vox_storage.timeline_days TO vox_storage_runtime;
