-- The Oracle verification stack can run against bare Supabase Postgres.
-- Storage's metadata tables are installed by the managed Storage service.
DO $migration$
BEGIN
    IF to_regclass('storage.buckets') IS NULL OR to_regclass('storage.objects') IS NULL THEN
        RAISE NOTICE 'Supabase Storage is unavailable. Skipping Vox meeting bucket.';
        RETURN;
    END IF;

    INSERT INTO storage.buckets (id, name, public, file_size_limit, allowed_mime_types)
    VALUES ('vox-meetings', 'vox-meetings', false, 33554432, ARRAY['text/markdown']);

    CREATE POLICY vox_meetings_select ON storage.objects FOR SELECT TO authenticated
    USING (bucket_id = 'vox-meetings' AND (storage.foldername(name))[1] = (SELECT auth.uid()::text));

    CREATE POLICY vox_meetings_insert ON storage.objects FOR INSERT TO authenticated
    WITH CHECK (
        bucket_id = 'vox-meetings'
        AND (storage.foldername(name))[1] = (SELECT auth.uid()::text)
        AND cardinality(storage.foldername(name)) = 1
        AND storage.filename(name) ~ '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\.md$'
    );

    CREATE POLICY vox_meetings_update ON storage.objects FOR UPDATE TO authenticated
    USING (bucket_id = 'vox-meetings' AND (storage.foldername(name))[1] = (SELECT auth.uid()::text))
    WITH CHECK (
        bucket_id = 'vox-meetings'
        AND (storage.foldername(name))[1] = (SELECT auth.uid()::text)
        AND cardinality(storage.foldername(name)) = 1
        AND storage.filename(name) ~ '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\.md$'
    );

    CREATE POLICY vox_meetings_delete ON storage.objects FOR DELETE TO authenticated
    USING (bucket_id = 'vox-meetings' AND (storage.foldername(name))[1] = (SELECT auth.uid()::text));
END;
$migration$;
