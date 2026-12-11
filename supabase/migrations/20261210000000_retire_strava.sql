UPDATE vox_storage.bindings
SET active = false, generation = generation + 1
WHERE module = 'strava' AND active;
