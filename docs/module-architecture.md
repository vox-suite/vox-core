# Vox module architecture

Connections renders the deployed module catalog and the effective permissions for the signed-in tenant. Core serves both from the same declarations used to enforce storage operations, module links, and agent dispatch. The coverage field remains partial while legacy runtimes are deployed.

## Declare a module

Add a Rust ModuleSpec alongside the implementation. A connector can use ModuleSpec::connector with its existing resource manifest, setup description, and an explicit activity export. Core registers executable adapters in its composition root. A catalog entry describes installed code. A node or browser form cannot create an executable capability.

| Declaration | What Core validates |
| --- | --- |
| Owned resources | Stable resource IDs, types, schema versions, and provider keys |
| Storage access | One resource and a purpose per grant. Read, Write, and Delete are separate |
| Export | A resource, an allowlist of fields, a versioned schema, and a purpose |
| Input | A versioned schema, a purpose, and an installed receiver |
| Service access | An installed service target, an operation, and a purpose |
| UI slot | A host-owned slot ID and capacity. A slot declaration carries no data access |

The provider declarations in Vox Connections cover Spotify, PlayStation, Steam, GitHub, DevRev, Google Calendar, Gmail, YouTube, and Strava. Gmail has credential and sync capabilities and deliberately declares zero activity exports. Setup metadata drives Desktop's OAuth, credential, archive import, and repository-selection controls. The provider clients still own OAuth and API transport details.

## Connect modules

A relationship names the authenticated tenant's source instance, an export, and a target input. Core compares the schema versions and checks the active source Read grant before persisting the link. It rejects a missing receiver, incompatible schemas, and another tenant's instance. Adding a new source implementing the existing activity schema leaves Timeline and Desktop code untouched. Register a receiver for a new consumer. One consumer instance can accept multiple explicitly authorized sources.

Connector sync owns writes to the connector's records. Projection delivery resolves committed change references through the scoped source read. A receiver gets only the declared fields and receipt metadata. It writes through its own scope. Timeline can delete its own projection while the connector's original remains governed by the connector grant. Existing module links backfill committed records through the same durable delivery queue. Each subsequent record write enqueues deliveries in its transaction. A retry keeps the link, source record, and revision, so it can be applied idempotently. Timeline hides projections whose source link or read grant is no longer effective.

## Agent and UI boundaries

Agent, Orchestrator, and Model declare their own Invoke relationships. The configured Orchestrator offers registered tools and checks permissions before executing one. A connector export or a UI slot contributes no model-input permission. The greenfield model runtime has no connector-data tool. Legacy-auth Timeline uses the legacy origin. Existing legacy history requires a separate migration to appear in greenfield Timeline.

Timeline declares summary and detail slots. The current connected activity exporters run headlessly. When a module contributes UI, a host renderer should claim a declared slot and enforce its capacity, while using the contributor's scoped output. An in-process Rust adapter is trusted code. A remotely distributed adapter or renderer needs isolation and an explicit capability transport before it can run with tenant data.
