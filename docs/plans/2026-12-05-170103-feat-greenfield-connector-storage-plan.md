---
title: Greenfield Vox connector storage
type: feat
date: 2026-12-05
artifact_contract: ce-unified-plan/v1
product_contract_source: ce-plan-bootstrap
execution: code
---

# Greenfield Vox connector storage

## Goal Capsule

**Objective.** A new Vox module can declare its records and create, read, update, and delete them through the same storage interface as other modules. Adding that module does not require changing a shared domain table or teaching Core its business rules.

**Means.** A Core-owned storage service provisions and protects typed PostgreSQL tables from module resource declarations. Vox Connections supplies those declarations and calls the scoped service.

**Delivery.** Build the first slice on isolated replacement branches, starting with the storage contract and connector fixture in Vox Connections. Pin that revision in the new Core and run it against the same storage service as an internal module fixture. Review both before scheduling any production cutover or replacing the old database.

## Product Contract

### Requirements

- R1. Build the storage foundation for greenfield Vox Core and Vox Connections. Each module owns its record definitions and can evolve them independently.
- R2. Internal and external modules share the same resource declaration and CRUD contract. A module can opt out of storing records.
- R3. Only an authorized module instance can read or mutate its own records. Users can belong to multiple connections of the same kind. A revoked connection loses its ability to write.
- R4. Connector retries, concurrent edits, and old events must preserve record identity and avoid overwriting newer data. The caller can distinguish a write conflict from an invalid record.
- R5. A committed change can be picked up by a future Timeline, Pulse, or other subscriber. Consumers receive a stable source reference and can distinguish creation, update, and deletion.
- R6. Carry enough field metadata to validate and store records now, and to support display and editing decisions in a later phase.

### Scope Boundaries

This slice includes the schema declaration, resource provisioning, scoped CRUD, and transactional change recording. The two fixtures exercise the same service from different kinds of module. A future app-facing API is a separate capability on a module and will use the same storage beneath it.

### Deferred to Follow-Up Work

- A comprehensive data-type catalog, field renderers and editors, device APIs, the canvas, recipe execution, and marketplace distribution. Recipes remain configuration on wires between modules.
- Real provider onboarding and credential lifecycle, third-party module execution or remote SDK transport, agent access, cross-module querying, and production Timeline/Pulse integrations.
- Existing-data import, retention and erasure operations, and production cutover. Retiring old source code and deciding the fate of old data are separate decisions. The storage slice uses a fresh database and cannot run a cutover.

## Planning Contract

### Key Technical Decisions

- KTD1. **The module owns its schema. Core owns SQL.** Use a versioned manifest with a stable module and resource ID, field names, types, nullability, and whether the resource has a stable provider key. A privileged provisioning command applies reviewed declarations using a fixed type whitelist. It creates one physical table per installed resource type across all users. Tenants and linked accounts occupy separate rows. The account-link and sync paths never provision tables. A registry resolves logical resources to server-owned SQL identifiers. Runtime CRUD binds values and accepts logical resource IDs and typed filters.
- KTD2. **Issue a storage handle for one module instance.** The Core host derives tenant, module, allowed resources, connection or installation ID, and permitted operations from its trusted context. Authorization is checked on every operation, including Get and List. Verify the active binding generation transactionally and lock the binding for mutations so a stale grant cannot commit after revocation. Use a separate provisioning role and a non-owner runtime role without `BYPASSRLS`. Enforce tenant and instance scoping in the service and in row policies. Set scope transaction-locally on pooled connections. An in-process handle is for trusted code. A marketplace connector will need an isolated or remote execution boundary before it receives access. [PostgreSQL row security](https://www.postgresql.org/docs/18/ddl-rowsecurity.html)
- KTD3. **Keep the first type vocabulary small.** The initial manifest maps text to `text`, booleans to `boolean`, signed integers to `bigint`, exact decimals to `numeric`, IDs to `uuid`, and instants to `timestamptz`. Use a declared string encoding for exact decimals and full-range 64-bit integers at a JSON boundary. Instants carry an offset on input and normalize to UTC. Required and nullable are explicit. Reserve field metadata for meaning such as `occurred_at` versus `observed_at`. A later color type can use a validated wire value and its own semantic metadata. Keep date-only, local time, units, references, and edit policies in the later type-design pass.
- KTD4. **Give user edits and provider sync different write semantics.** A record has a Vox-generated ID, revision, creation time, and last-update time. Scope operation IDs to the tenant, module instance, and resource. Core commits the operation ID, request fingerprint, and original result ID and revision with each idempotent mutation. An authorized retry returns that receipt even if the row has changed since. Reusing the ID with a different request yields a conflict within the same scope. Update and delete require the expected Vox revision. Provider upsert uses a stable key in the same resource scope and a comparable source revision when the provider supplies one. For sources without comparable revisions, acquire a fenced sync run before fetching a fresh snapshot. Treat unversioned notifications as reconciliation triggers. Check the fence against each write so an older run cannot commit after a newer run takes ownership. Advance the accepted source revision even when the payload is unchanged. An unchanged payload adds no Vox revision or change record.
- KTD5. **Commit record changes and their notification together.** Write a reference-only change to a Postgres outbox in the record transaction. Include a unique change ID, stable source reference, operation, resource schema version, and record revision. The reference consists of the module instance, logical resource, and Vox record ID, under the tenant scope. Keep a tombstone on delete, reserve its provider key, and exclude it from normal reads. Ordinary upserts cannot revive it. Restoration is a later explicit operation. A later processor that reads current state must use the revision actually returned. A domain that needs every transition can model those transitions as append-only source records. [PostgreSQL transactions](https://www.postgresql.org/docs/18/tutorial-transactions.html) · [Debezium outbox pattern](https://debezium.io/documentation/reference/stable/transformations/outbox-event-router.html)
- KTD6. **Start with additive schema changes.** Apply provisioning operations once with a resource lock and expose a version only after its schema and row policies are installed. Start with adding nullable fields. Reject drops, incompatible type changes, and unregistered field names. All payload writes declare their schema version. Check that version against the active declaration in the same transaction as the mutation, serialized with schema activation. This keeps an old client sending a full record from clearing fields added by a newer version. A later breaking upgrade can use a reviewed backfill and staged activation.

### High-Level Technical Design

`Module resource declaration → trusted provisioner → resource table + registry`

`Authenticated module call → scoped handle → validate access and record → record + outbox in one transaction`

`Pending declaration → provisioned and verified → active`. A failed provisioning attempt keeps the last active version addressable.

| Operation | Contract |
| --- | --- |
| Create | Validated data plus a stable operation ID. Returns the saved ID and revision. |
| Get | Vox record ID resolves inside the caller's resource and instance. Return a scoped missing result for unavailable records. |
| List | Bounded page size and opaque cursor over a stable sort key. Start with one indexed ordering. |
| Update | Validate the complete replacement against the active declaration and require the expected revision. |
| Delete | Require the expected revision, mark the row deleted, and write a delete change. A repeated operation can return the original result. |
| Provider upsert | Require a stable provider key and ordering protection. Return whether a record changed. |

The provider performs network I/O before opening a storage transaction. The first slice proves isolated per-record writes. If a later connector persists a batch and a cursor, update the cursor only after all corresponding writes commit. Use one bounded transaction when the cursor must be atomic with that batch.

### Cases that challenge the design

| Case | Expected design behavior |
| --- | --- |
| Spotify sync retries a playback | The same provider record resolves to the same Vox ID. Ingestion time stays distinct from playback time. |
| Calendar exposes provider fields and Vox notes | The provider owns the event fields. Local notes can be a separate Vox-owned resource referencing the event, avoiding competing writers. |
| A user relinks an account during an in-flight sync | Revocation and writes serialize through the binding. A different account gets a new instance and cannot reuse the old account's rows. |
| Hue only controls a live bulb | The module declares zero activity resources. Storage can still hold connection state through the host's separate credential and connection services. |
| Timeline needs a cross-source feed | It can own its projection table and read it through its own app API later. A recipe resolves source references through an authorized module boundary. |
| A provider delivers a correction out of order | A comparable provider revision rejects the stale correction. If the provider offers no ordering, the connector uses a fenced reconciliation run. |

## Implementation Units

### U1. Define the module storage contract and connector fixture

- **Goal and requirements** Establish the API between the greenfield repositories for R1, R2, and R6. Vox Connections owns the public Rust contract and serialized manifest. Core implements the storage handle. The contract contains no database driver or host dependency.
- **Proposed Connections files** `src/storage_contract.rs`, contract serialization tests, and a connector fixture available to Core's integration tests through test support.
- **Test scenarios** A fixture declares playback records and performs CRUD using only the exported contract. A no-storage module can declare zero resources.

### U2. Provision resource tables

- **Goal and requirements** Implement R1, R2, and R6 using KTD1, KTD3, and KTD6. Depends on the U1 contract revision.
- **Proposed Core files** `Cargo.toml`, `src/storage/manifest.rs`, `src/storage/provisioning.rs`, first greenfield migrations under `migrations/`, and `tests/module_storage_schema.rs`.
- **Test scenarios** A declaration provisions one table usable by two connections. Concurrent installation yields one active version. Adding a nullable field preserves old reads. Invalid declarations and failed provisioning leave the previous version active.

### U3. Implement scoped module CRUD and provider upsert

- **Goal and requirements** Implement R2–R4 using KTD2, KTD4, and KTD6. Depends on U2.
- **Proposed Core files** `src/storage/records.rs` and `tests/module_storage_crud.rs` in the replacement Core tree.
- **Test scenarios** The Connections fixture and a Core-owned internal fixture share the real service. A caller receives a scoped missing result when it uses another tenant's record ID. Account and module boundaries remain enforced through the runtime DB role. Concurrent writes with the same expected revision produce one winner. Duplicate creates return the original ID and revision, changing the body for the same operation ID conflicts, and separate tenants and accounts can reuse the same operation ID independently. An unchanged source revision 5 advances the watermark, so revision 4 is rejected. A writer using schema v1 and the latest record revision receives a schema conflict and leaves the populated v2 field intact. A replacement sync prevents commits from the stale run. A revoked handle loses read and write access.

### U4. Record changes and prove the end-to-end contract

- **Goal and requirements** Implement R5 and verify R1–R4 together using KTD4 and KTD5. Depends on U3. The outbox has one test reader. A production dispatcher is deferred.
- **Proposed Core files** `src/storage/changes.rs`, the outbox migration, and `tests/module_storage_changes.rs`.
- **Test scenarios** Inject failures before commit and verify that both record and change roll back. Create, update, and delete return the same source reference. A replayed upsert produces no duplicate change. A late upsert cannot resurrect a tombstone even when its provider revision is higher than the last accepted revision. The test reader can resolve an authorized source reference and recognizes when the current revision is newer than the change it received.

## Verification Contract

- Run `cargo fmt --check` and `cargo test` in both replacement repositories. Core must compile against the pinned Connections revision and exercise that fixture through the same handle as the internal module.
- Run the three named integration test targets against disposable real Postgres with the provisioning and runtime roles separated. Make this a CI gate for the storage slice.
- Run fresh install, additive upgrade over seeded rows, concurrent writes, and revoke races. A reused pooled connection must never inherit a previous tenant's scope.
- Use local fixtures. A connector network outage, provider account, or live deployment must not be needed to verify this storage phase.

## Definition of Done

- Both fixtures can declare and store resources through the same scoped CRUD contract. Adding a third declaration requires no provider-specific branch in Core.
- Scoped PostgreSQL tests demonstrate account isolation, safe write retries, conflict handling, and atomic change recording.
- A resource can add a nullable field without rewriting another module's table or reassigning existing record IDs.
- The fresh build and database can be exercised independently of the old environment. Existing-data disposition remains a separate cutover decision.

## Sources

- Existing Core's `src/application/records.rs`, `src/storage/records.rs`, and `src/db/mod.rs` show the current JSONB CRUD, revision checks, and database setup. These informed the acceptance cases for the replacement.
- Existing Vox Connections' `src/accounts.rs` and `docs/personal-integrations.md` show the coupled ingestion interface and source identity and timestamp cases. Paths in this bullet are relative to the sibling Vox Connections checkout.
- The earlier mapping probe at `/tmp/compound-engineering-501/ce-prototype/2026-12-05-vox-mapping.M1zZ1R/connector_wires.py` is machine-local and best effort. Its replay and stable-reference cases informed this plan. The requirements above govern if the probe is unavailable.
