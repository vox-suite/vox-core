# Vox rewrite inventory

## Bridge

The [voice service](https://github.com/vox-suite/vox-bridge/tree/main/src) handles incoming Twilio calls and bidirectional media streams. It verifies Twilio signatures, creates or reuses a Postgres call session, returns TwiML, and matches the media stream to that session. It handles stream lifecycle and stores active, stopped, and failed session states.

Bridge buffers incoming 8 kHz μ-law audio for AssemblyAI streaming transcription, flushes the final buffer when the stream ends, and sends synthesized audio back through Twilio. Playback can interrupt a reply, clear Twilio's buffer, and discard stale audio. The current voice loop feeds the final transcript to speech synthesis.

## Connections

The [Rust contract](https://github.com/vox-suite/vox-connections/blob/main/src/storage_contract.rs) defines versioned module and resource declarations, field validation, canonical JSON values, scoped CRUD and sync interfaces, and stable record references.

The [data type specification](https://github.com/vox-suite/vox-connections/blob/main/docs/data-types.md) describes JSON and Postgres mappings and future display and edit controls. The implementation supports 21 types.

- Text, boolean, integer, decimal, float, and UUID
- Instant, date, time, local date-time, duration, and time zone
- Choice, color, URL, email, phone, and Markdown
- Closed typed objects, ordered homogeneous lists, and record references

A record reference carries the module instance, resource, and record ID. Reading its target requires a grant for that target.

## Core

- Provisions a typed Postgres table for each declared resource. Scalar fields use Postgres types. Objects, lists, and references use validated JSONB. [Supabase migration](../supabase/migrations/20261205000000_module_storage.sql)
- Separates schema provisioning from runtime queries. Issues, opens, and revokes tenant- and module-scoped storage grants backed by Postgres row-level security. [Storage access](../src/lib.rs)
- Implements create, read, paginated list, update, delete, and provider upsert through the scoped Rust API. Supports idempotency receipts, revision checks, provider ordering, and tombstones. [Record implementation](../src/records.rs)
- Tracks schema versions and supports additive upgrades that introduce optional nullable fields. [Provisioning](../src/provisioning.rs)
- Writes the record change to a durable outbox in the same transaction. Consumers can use the stable reference to identify the source record. [Outbox](../src/changes.rs)

## Verification and remaining scope

The JSON and storage suites passed against the local Supabase stack before the suites and their fixtures were removed. Build and lint checks remain available.

Live provider accounts and sync, hosted Supabase verification, and production data migration are outside this checkpoint. Outbox delivery, Timeline and Pulse consumers, client APIs, and agent integration are still to be built. Asset references, geo points, money, quantities, and opaque JSON remain in the data type spec for future implementation.
