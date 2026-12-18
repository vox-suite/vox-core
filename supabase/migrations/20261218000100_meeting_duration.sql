-- Older records only have frame counts in the snapshot. Derive duration
-- for the requested page without sending transcript bodies to the client.
CREATE OR REPLACE FUNCTION vox_storage.meeting_page(
    owner_id uuid, binding_id uuid, binding_generation bigint, page_size bigint, page_offset bigint, term text
) RETURNS TABLE (listing text, has_recap boolean)
LANGUAGE plpgsql VOLATILE SECURITY INVOKER SET search_path = pg_catalog AS $$
BEGIN
    RETURN QUERY EXECUTE format($query$
        SELECT CASE WHEN f_listing::jsonb ? 'duration_ms' THEN f_listing ELSE
            (f_listing::jsonb || jsonb_build_object('duration_ms', (
                SELECT ceil(greatest(
                    CASE WHEN mic_frames ~ '^[0-9]{1,18}$' THEN mic_frames::numeric END,
                    CASE WHEN system_frames ~ '^[0-9]{1,18}$' THEN system_frames::numeric END,
                    0
                ) / 16)::bigint
                FROM json_to_record(f_snapshot::json) AS audio(mic_frames text, system_frames text)
            )))::text END, f_summary <> ''
        FROM vox_storage.%I WHERE tenant_id=$1 AND instance_id=$2 AND deleted_at IS NULL
          AND ($5::text IS NULL OR strpos(lower(f_listing::jsonb ->> 'title'), lower($5)) > 0)
        ORDER BY f_created DESC, id DESC LIMIT $3 OFFSET $4
    $query$, vox_storage.workspace_table(owner_id, binding_id, binding_generation, 'meetings', 'records'))
    USING owner_id, binding_id, page_size, page_offset, term;
END;
$$;
