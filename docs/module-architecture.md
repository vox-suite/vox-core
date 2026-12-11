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

The provider declarations in Vox Connections cover Spotify, PlayStation, Steam, GitHub, DevRev, Google Calendar, Gmail, and YouTube. Gmail has credential and sync capabilities and deliberately declares zero activity exports. Setup metadata drives Desktop's OAuth, credential, archive import, and repository-selection controls. The provider clients still own OAuth and API transport details.

Each installed connector registers its executable functions on its ModuleSpec. Core resolves the registered handlers for sync and import jobs, Agent queries, and linked Timeline deliveries. A function declares a stable ID, a display name, an icon key, its operation, versioned input and output schemas, and model access. Connections uses the catalog to show owned tables and callable functions as separate icons. Existing export IDs remain stable for saved module links. A named format function reuses the same mapping when it reads records on demand.

The signed-in caller can invoke a registered function at `POST /v1/connector-accounts/{provider}/functions/{function}`. Core resolves the account against the authenticated tenant and the selected provider. Read and format functions use scoped storage. Sync and archive import write through the existing connector jobs. The agent discovers operational sync status for linked accounts and can use GitHub's activity projection when a user selects an account for that message. When a user selects Spotify, the agent can request an inclusive start and exclusive end for Get songs. Core renders the results directly in Vox. The live trace events contain only the registered module and function IDs and the caller path.

## One Database module

The Database node represents Core’s `StorageHost`. This host creates the Supabase Postgres connections and issues scoped storage handles for declared module resources. All connector and feature storage goes through this node. Modules never own database credentials or open a separate SQL database. The account setup client can authenticate users; authentication does not grant a module data access.

Meetings owns its capture operation, workspace contribution, durable record schema, and agent projections. Desktop presents the workspace and operates temporary audio files. The Database module owns each durable record. Register summary and transcript reads separately and check the saved grant at discovery and invocation. A file object is a storage implementation detail; the agent receives a scoped projection.

Desktop holds temporary capture jobs and retries delivery while Core is unavailable. Core upserts each completed snapshot against the capture ID and revision. Desktop discards the job after Core acknowledges the final snapshot. The Meetings library and exports read saved records from Core. The agent reads the named summary or transcript projection rather than the full snapshot.

## Connect modules

### Vox Module Contract

Open a connector on the Connections canvas to edit its contract. Core stores the JSON in `vox_connectors.module_contracts` for the signed-in tenant and the connector's stable module ID. Existing installs use the installed module defaults until a contract is saved. For Spotify those defaults are:

```json
{
  "orchestrator": ["get_songs_played"],
  "sync_to_database": true
}
```

Core validates function IDs against the installed module's agent allowlist. It checks saved permissions during tool discovery and again before invocation. Spotify reads also require an explicitly selected, linked account. Turning off database sync stops new sync jobs from starting. Jobs already claimed can finish, and storage still checks each write against its resource grant.

Event subscriptions are account-specific. Use the subscriber controls in the connector inspector to connect an account's export to a compatible receiver input. Core stores each subscription in `vox_storage.module_links` and checks the active link and source grant during delivery. A subscription exposes only the event's declared data. The topology response combines the installed declarations, saved contract, storage grants, and active subscriptions to draw the canvas.

A relationship names the authenticated tenant's source instance, an export, and a target input. Core compares the schema versions and checks the active source Read grant before persisting the link. It rejects a missing receiver, incompatible schemas, and another tenant's instance. Adding a new source implementing the existing activity schema leaves Timeline and Desktop code untouched. Register a receiver for a new consumer. One consumer instance can accept multiple explicitly authorized sources.

Connector sync owns writes to the connector's records. Projection delivery resolves committed change references through the scoped source read. A receiver gets only the declared fields and receipt metadata. It writes through its own scope. Timeline can delete its own projection while the connector's original remains governed by the connector grant. Existing module links backfill committed records through the same durable delivery queue. Each subsequent record write enqueues deliveries in its transaction. A retry keeps the link, source record, and revision, so it can be applied idempotently. Timeline hides projections whose source link or read grant is no longer effective.

Spotify exposes three capabilities on Connections. **Sync songs** writes playback records to Spotify’s Songs played table. **Get songs** reads that table for the agent’s requested date range. **Emit songs played event** runs when a playback change commits. The record and its durable change reference commit together. For each linked account, Timeline consumes the change, reads the allowed fields, and writes a Timeline entry with a reference to the Spotify record. The canvas shows the scoped read grant and the event route from Spotify’s emitter to Timeline.

Timeline registers Create timeline entry, Update timeline entry, and Fetch timeline entries. Fetch accepts a time range and an optional source module ID. Omit the source to include all visible entries, or pass `timeline` for user-created entries.

## Agent and UI boundaries

Agent, Orchestrator, and Model declare their own Invoke relationships. The configured Orchestrator offers registered tools and checks permissions before executing one. A connector function’s model access is declared in the function registry. Legacy-auth Timeline uses the legacy origin. Existing legacy history requires a separate migration to appear in greenfield Timeline.

Timeline declares summary and detail slots. The current connected activity exporters run headlessly. When a module contributes UI, a host renderer should claim a declared slot and enforce its capacity, while using the contributor's scoped output. An in-process Rust adapter is trusted code. A remotely distributed adapter or renderer needs isolation and an explicit capability transport before it can run with tenant data.

## Conversation-only phone calls

Bridge owns Twilio media and the two AssemblyAI sockets. It greets the caller immediately after the sockets connect, forwards 60 ms batches of native 8 kHz μ-law audio to STT, and submits a final transcript to Core. Core applies the Vox phone personality and invokes its configured model with no tools. Bridge sends the completed reply to TTS. A partial transcript interrupts pending inference and clears playback. Up to four fully played exchanges stay in memory for that call. Twilio playback marks determine which replies enter context.

Bridge uses the private Compose URL in `VOX_CORE_VOICE_URL` for `POST /internal/voice/reply`. Both services need the same `VOX_VOICE_SERVICE_TOKEN`. Oracle's configuration renderer reads that secret from Secret Manager. Core also needs `VOX_AGENT_MODEL` and its provider credential. Caller transcripts, identity, and connector permissions are separate from the service credential. This route uses no tenant storage.

The processing stages follow the [Pipecat pipeline](https://docs.pipecat.ai/pipecat/learn/pipeline). Interruption and final-turn handling follow the distinction in [LiveKit's turn guide](https://docs.livekit.io/agents/logic/turns/).

### Agent Identity

The Connections canvas exposes an Agent Identity node with a display name, persona preset and AssemblyAI speaking voice. Core persists one identity per authenticated account. Desktop agent turns use that account’s name and persona. In Agent Identity → Phone calls, a signed-in user can add or change their Supabase account phone using SMS verification. This requires the project’s phone provider to be configured. The number is used only to select presentation on an incoming call. For phone calls, Bridge extracts the originating number from the signed Twilio webhook. Core matches it to one active Supabase user with a confirmed phone and returns that user's presentation settings. Each Bridge and Core replica using the same account database sees the same settings. The profile travels with the call start and applies to its greeting, TTS socket, and turns, even when a different Bridge replica accepts the media stream. Missing, unconfirmed, or ambiguous numbers get the Vox default. Caller ID grants no account access or tools.
