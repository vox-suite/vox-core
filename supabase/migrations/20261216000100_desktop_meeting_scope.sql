-- Only a redeemed Desktop ticket can bind a voice session to an account.
CREATE TABLE vox_connectors.desktop_voice_owners(
  session_id uuid PRIMARY KEY REFERENCES public.voice_sessions(id) ON DELETE CASCADE,
  tenant_id uuid NOT NULL REFERENCES auth.users(id) ON DELETE CASCADE
);
ALTER TABLE vox_connectors.desktop_voice_owners ENABLE ROW LEVEL SECURITY;
REVOKE ALL ON vox_connectors.desktop_voice_owners FROM PUBLIC,anon,authenticated;
