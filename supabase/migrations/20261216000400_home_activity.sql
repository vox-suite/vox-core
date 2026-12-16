-- Same binding, grant and live-link checks as timeline_days. Reduce the entire
-- local day before it leaves storage. Only the next title per source is needed.
CREATE FUNCTION vox_storage.home_activity(
    owner_id uuid, binding_id uuid, binding_generation bigint, links jsonb,
    as_of timestamptz, zone text
) RETURNS TABLE (source text, bins jsonb, seconds bigint, upcoming bigint, next_at timestamptz, next_title text)
LANGUAGE plpgsql VOLATILE SECURITY INVOKER SET search_path = pg_catalog AS $$
DECLARE
    resource text := vox_storage.workspace_table(owner_id, binding_id, binding_generation, 'timeline', 'events');
BEGIN
    RETURN QUERY EXECUTE format($query$
        WITH activity AS (
            SELECT coalesce(f_source_module,'timeline') AS origin,
                   f_occurred_at AS at_time, id, f_title,
                   extract(hour FROM f_occurred_at AT TIME ZONE $5)::int / 4 AS bucket,
                   greatest(0,extract(epoch FROM least(coalesce(f_ended_at,f_occurred_at),$4)-f_occurred_at)) AS elapsed
            FROM vox_storage.%I
            WHERE tenant_id=$1 AND instance_id=$2 AND deleted_at IS NULL
              AND f_source_withdrawn IS NOT TRUE AND (f_input_link IS NULL OR $3::jsonb ? f_input_link::text)
              AND f_occurred_at >= date_trunc('day',$4,$5)
              AND f_occurred_at < $4 + interval '24 hours'
        )
        SELECT origin,
               to_jsonb(ARRAY[
                 count(*) FILTER (WHERE at_time <= $4 AND bucket=0),
                 count(*) FILTER (WHERE at_time <= $4 AND bucket=1),
                 count(*) FILTER (WHERE at_time <= $4 AND bucket=2),
                 count(*) FILTER (WHERE at_time <= $4 AND bucket=3),
                 count(*) FILTER (WHERE at_time <= $4 AND bucket=4),
                 count(*) FILTER (WHERE at_time <= $4 AND bucket=5)
               ]),
               sum(elapsed)::bigint,
               count(*) FILTER (WHERE at_time > $4),
               min(at_time) FILTER (WHERE at_time > $4),
               (array_agg(left(f_title,100) ORDER BY at_time,id) FILTER (WHERE at_time > $4))[1]
        FROM activity GROUP BY origin ORDER BY origin
    $query$, resource) USING owner_id, binding_id, links, as_of, zone;
END;
$$;
REVOKE ALL ON FUNCTION vox_storage.home_activity FROM PUBLIC;
GRANT EXECUTE ON FUNCTION vox_storage.home_activity TO vox_storage_runtime;
