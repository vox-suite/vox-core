-- Only the original, active full-access Blueprint installation needs upgrading.
UPDATE vox_storage.bindings
SET grants = jsonb_set(grants, '{0,delete}', 'true'::jsonb)
WHERE module = 'blueprint' AND active
  AND grants = '[{"resource":"sheets","read":true,"write":true,"delete":false}]'::jsonb;
