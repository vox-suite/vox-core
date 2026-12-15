-- Derived search index only. Source records and their revisions remain authoritative.
CREATE SCHEMA IF NOT EXISTS extensions;
CREATE EXTENSION IF NOT EXISTS vector WITH SCHEMA extensions;
GRANT USAGE ON SCHEMA extensions TO vox_storage_runtime;

CREATE TABLE vox_storage.meeting_passages (
  tenant_id uuid NOT NULL REFERENCES auth.users(id) ON DELETE CASCADE,
  instance_id uuid NOT NULL,
  meeting_id uuid NOT NULL,
  revision bigint NOT NULL,
  title text NOT NULL,
  source_app text NOT NULL,
  created_at timestamptz NOT NULL,
  projection text NOT NULL CHECK (projection IN ('summary','transcript')),
  part integer NOT NULL,
  start_ms bigint,
  body text NOT NULL,
  embedding extensions.vector(768),
  words tsvector GENERATED ALWAYS AS (
    setweight(to_tsvector('simple',title),'A') || setweight(to_tsvector('simple',body),'B')
  ) STORED,
  PRIMARY KEY (tenant_id, instance_id, meeting_id, projection, part)
);
CREATE INDEX meeting_passages_words ON vox_storage.meeting_passages USING gin(words);
CREATE INDEX meeting_passages_recency ON vox_storage.meeting_passages (tenant_id,instance_id,created_at DESC);
ALTER TABLE vox_storage.meeting_passages ENABLE ROW LEVEL SECURITY;
REVOKE ALL ON vox_storage.meeting_passages FROM PUBLIC,anon,authenticated;
GRANT SELECT,INSERT,UPDATE,DELETE ON vox_storage.meeting_passages TO vox_storage_runtime;
CREATE POLICY meeting_passages_scope ON vox_storage.meeting_passages TO vox_storage_runtime
USING (tenant_id = nullif(current_setting('vox.tenant_id',true),'')::uuid
   AND instance_id = nullif(current_setting('vox.instance_id',true),'')::uuid);

CREATE FUNCTION vox_storage.clear_revoked_meeting_passages() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path=pg_catalog AS $$
BEGIN
  IF TG_OP='DELETE' THEN
    DELETE FROM vox_storage.meeting_passages WHERE tenant_id=OLD.tenant_id;
  ELSE
    DELETE FROM vox_storage.meeting_passages WHERE tenant_id=NEW.tenant_id
      AND ((projection='summary' AND NOT NEW.summary) OR (projection='transcript' AND NOT NEW.transcript));
  END IF;
  RETURN NULL;
END;
$$;
REVOKE ALL ON FUNCTION vox_storage.clear_revoked_meeting_passages() FROM PUBLIC;
CREATE TRIGGER clear_revoked_meeting_passages AFTER UPDATE OR DELETE ON vox_connectors.meeting_access
FOR EACH ROW EXECUTE FUNCTION vox_storage.clear_revoked_meeting_passages();

-- Recheck the specific projection in Postgres, including for late embedding jobs.
CREATE FUNCTION vox_storage.can_search_meeting(kind text) RETURNS boolean
LANGUAGE sql STABLE SECURITY DEFINER SET search_path=pg_catalog AS $$
  SELECT EXISTS (
    SELECT FROM vox_connectors.meeting_access a
    WHERE a.tenant_id=nullif(current_setting('vox.tenant_id',true),'')::uuid
      AND ((kind='summary' AND a.summary) OR (kind='transcript' AND a.transcript))
  )
$$;
REVOKE ALL ON FUNCTION vox_storage.can_search_meeting(text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION vox_storage.can_search_meeting(text) TO vox_storage_runtime;
CREATE POLICY meeting_passages_grant ON vox_storage.meeting_passages AS RESTRICTIVE
  TO vox_storage_runtime USING (vox_storage.can_search_meeting(projection));
