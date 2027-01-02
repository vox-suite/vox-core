# Blueprint storage

Production uses the existing managed PostgreSQL database with VOX_BLUEPRINT_STORAGE=postgres. Each account-scoped sheet row holds a gz1-prefixed checksum and Base64-encoded gzip payload in its snapshot field. A single revision-checked write commits content, title and revision together. The library query only selects ID, title and modification time. Database backups should include the vox_storage schema. Storage grows with the number and size of sheets.

S3 remains optional. Setting VOX_BLUEPRINT_BUCKET takes priority. Bucket mode reads existing inline snapshots as well. Keep that bucket configured once you have written external objects.

## Optional S3 storage

1. Create a private bucket with public access blocked. Grant the Core identity object read and write access (`s3:GetObject`, `s3:PutObject`) under `blueprints/*`. Use separate buckets for production and tests.
2. Set `VOX_BLUEPRINT_BUCKET` to the bucket name and `AWS_REGION` to its region in the Core service environment. Compose loads `core.env`. For a compatible service, set `AWS_ENDPOINT_URL_S3` to its HTTPS endpoint.
3. Use a workload role supported by the S3 client, or inject `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and, for temporary credentials, `AWS_SESSION_TOKEN` through the service secret manager. Keep credentials out of desktop builds and version control.
4. Restart Core with the new binary and configuration. Open a sample, wait for saving to finish, close it and reopen it from **Blueprint → Sessions**. Verify another account cannot list or reopen it.

Without either configuration, the rest of Core can start. Blueprint saves fail visibly. Desktop keeps a local recovery copy. Retry failed writes before switching devices.

## File format and recovery

In S3 mode each object is a gzip-compressed JSON snapshot at `blueprints/<account UUID>/v1/<SHA-256 of uncompressed JSON>.json.gz`. Core uses fast gzip, checks the digest on read and limits decompressed JSON to 16 MiB. The HTTP save body, including its envelope, also has a 16 MiB limit. Desktop sends JSON to Core. Compression applies between Core and S3.

Snapshots include drawing data, timing settings, locked answers, received feedback and the full submitted message history within the sheet limit. The selected step, reading index and animation offset travel with the sheet. Unsent text, voice tickets and microphone audio are excluded. A submitted answer is saved before feedback is available and can be checked again if grading failed.

In bucket mode Core uploads before publishing the new revision. Retry uses the same operation ID. A conflict leaves the remote sheet unchanged and allows saving the local one separately. Back up both PostgreSQL and the bucket. Superseded or unreferenced objects can remain in S3. There is no automatic garbage collection. Avoid blanket expiry rules, which could remove an older object still referenced by a current sheet.

## Checks

Run `cargo test --locked --lib connections::blueprints` for the compression and lock checks. The ignored integration test needs an isolated, migrated PostgreSQL database with `VOX_TEST_ADMIN_URL` and `VOX_TEST_RUNTIME_URL`, and uses Postgres by default. For the S3 path use loopback s3rver with a private `vox-test` bucket at `VOX_TEST_S3_ENDPOINT`. Run `cargo test --locked --lib connections::blueprints -- --include-ignored --nocapture` against those disposable services.
