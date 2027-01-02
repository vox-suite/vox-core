# Blueprint storage

Production uses the existing managed PostgreSQL database with VOX_BLUEPRINT_STORAGE=postgres. Each account-scoped sheet row holds a gz1-prefixed checksum and Base64-encoded gzip payload in its snapshot field. A single revision-checked write commits content, title and revision together. The library query selects ID, title, modification time, revision, optional task links and private view settings. It does not load drawing snapshots. Database backups should include the vox_storage schema. Storage grows with the number and size of sheets.

S3 remains optional. Setting VOX_BLUEPRINT_BUCKET takes priority. Bucket mode reads existing inline snapshots as well. Keep that bucket configured once you have written external objects.

## Linked task refreshes

Deploy Core before updating Desktop and Android. The Blueprint provisioner adds task references at version 2 and optional view settings at version 3. It upgrades a version 1 store in two steps. Rollbacks must retain the version 3 resource declaration. Each sheet can store up to 16 task references with the task ID, title at linking time and a comparison value from the task list. Older clients omit the sources field and keep existing links. An explicit empty list unlinks all tasks.

The task list supplies a version when Blueprint storage is enabled. The version covers title, description, state, deadline and checklist. Task details compare it with saved links. A preview uses the normal drawing request. Applying a reviewed drawing change saves the link version and drawing in the same revision. Links never grant access to a task or enter model context. Deleting a sheet clears its links.

## Explore Blueprint

Deploy Core before enabling the updated clients. Both snapshot modes use the same version 3 sheet index. The optional view stores a source name, layout, project name, explanation style and refresh preference. A client that omits the field preserves the current value. The sheet revision protects these settings and task links alongside the drawing. The view is separate from model context, raw records and the resume position.

Choose the chart icon on a sheet to open Explore Blueprint. Saving a view on a blank sheet creates a reusable briefing. A view fetches up to 50 records through the authenticated user route `POST /v1/connector-accounts/blueprints/briefing`. The source readers remain responsible for access. For Calendar, GitHub and DevRev, select an active account to read synced records directly. Core uses the registered event, commit and pull request, or assigned work reader for that account. The account selection lasts until you change sources or close the view. With no available account, a view can still show authorized Timeline metadata from active links. A failed account read never switches silently to another account. Connections shows active module links. Meeting summaries require separate summary access. Task details and meeting summaries are fetched on demand and capped at 2,000 characters. Spending requires an explicit reveal each session and shows only eligible visible posted debits. The client never sends a spending row to chat or a task.

Refresh runs on request and on returning to a visible view. With Refresh on changes enabled, open views respond to activity notifications and reconnects. They also check once a minute to recover missed events. Refresh only replaces the transient data. It leaves annotations and layout intact. Financial views require another reveal after hiding. A failed check clears the previous records. An explicit question can share the edited question text with Vox. A proposed time is a local drawing edit that syncs with the sheet and does not modify a calendar.

The user-only task command at `POST /v1/connector-accounts/blueprints/task` supports a reviewed create or complete. Creation reuses the same request ID on retry. Completion compares the current task version and writes against the observed row revision. The result is read back through Tasks. Optional linking is a separate revision-checked sheet save. If linking fails, the task still exists. These actions grant no new model access.

## Calendar and memory

Propose time adds a step to the sheet. Schedule event and Move event use the separate user-only endpoint `POST /v1/connector-accounts/blueprints/calendar`. The ordinary Calendar connection remains read-only. Configure the existing Google OAuth application for the additional `calendar.events.owned` scope before offering edits. A user must opt in on an already connected Google account. Core binds the request to that account and rejects a different identity or a callback missing the additional scope. Calendar permissions in the review form can disable edits in Vox. Revoking the Google grant is separate.

Only the primary calendar is supported. Creation reuses an event ID on retry within the same review. A move requires a synced event and a live preview of a single timed event owned by the user, without guests, recurrence or a lock. Core checks its version again and submits a conditional update. A successful receipt triggers a sync request. Check Calendar before retrying an uncertain result, especially if you closed the review.

Review saved context uses `POST /v1/connector-accounts/blueprints/memory`. This requires the chat agent, both `VOX_MEMORY_ENABLED=1` and `VOX_MEMORY_CHAT_ENABLED=1`, eligibility under the configured pilot, and the owner's enabled memory setting. The preview uses the same relevance and expiry policy as chat. The client rechecks matching facts and generation before copying one into an editable question. Sending the question saves that text with the sheet. Later memory deletion cannot remove a copy the user chose to send.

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

Run `cargo test --locked --lib --bin connector-api blueprint` for local checks including the loopback Calendar fixture. Add `-- --include-ignored --test-threads=1` against a disposable migrated database to check provider accounts, memory revocation, task receipts and sheet storage. The ignored integration test needs an isolated, migrated PostgreSQL database with `VOX_TEST_ADMIN_URL` and `VOX_TEST_RUNTIME_URL`, and uses Postgres by default. For the S3 path use loopback s3rver with a private `vox-test` bucket at `VOX_TEST_S3_ENDPOINT`. Run `cargo test --locked --lib connections::blueprints -- --include-ignored --nocapture` against those disposable services.
