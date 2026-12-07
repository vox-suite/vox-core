---
title: Make Connections reflect Vox runtime access
type: feat
date: 2026-12-07
artifact_contract: ce-unified-plan/v1
product_contract_source: ce-plan-bootstrap
execution: code
---

# Make Connections reflect Vox runtime access

## Goal Capsule

Make Connections the map of what the running Vox system can do. Every effective edge comes from the same rule that authorizes the corresponding operation. In a current, enforced part of the graph, a missing edge means that operation is unavailable through that path. A missing required hop also blocks any end-to-end capability that depends on it.

## Current implementation

| Area | What exists today |
| --- | --- |
| Desktop canvas | Agent, Orchestrator, and Database are placed locally. Edges come from linked provider kinds or saved recipes in local storage. An account link can imply a database wire, and a recipe can imply a mapping without backend execution. `vox-desktop/src/components/setup/setup-model.ts:309,338,392,414` and `vox-desktop/src/components/setup/setup-canvas.tsx:169`. |
| Greenfield Core and Connections | Spotify declares a typed `playback` resource and syncs through a scoped storage handle. Core assigns the same hard-coded read/write grant pattern to linked accounts. A storage tombstone uses that write grant. Greenfield Core exposes linking, sync, imports, and canvas activity. Its docs list agent and projection routes as future work. `vox-connections/src/providers/spotify.rs:21,224`, `vox-core/src/connections/mod.rs:266,370`, `vox-core/src/records.rs:480`, `vox-core/src/bin/connector-api.rs:329`, and `vox-core/docs/canvas-activity.md:13`. |
| Legacy assistant | A separately configured legacy Core directly registers a connected-app tool that can fetch Spotify. Its tool endpoint and Spotify-derived Timeline and Pulse data are independent access paths. Desktop sends connector-account requests and general Core requests through separate clients. `legacy vox-core/src/agents/conversation.rs:239`, `legacy vox-core/src/agents/tools/connections.rs:16`, `legacy vox-core/src/agents/tools/export.rs:147`, `legacy vox-core/src/fresh_connections.rs:150`, and `vox-desktop/src-tauri/src/sync_client.rs:140`. |
| Fortify | The inspected Vox source establishes no Fortify adapter, endpoint, or runtime contract. The design below proposes its role. |

Greenfield source references use the `.storage-rewrite` worktrees for Core and Connections. The top-level `vox-core` checkout is the legacy source. This is a source review of the local Desktop branch and the greenfield deployment-branch revision.

## Product contract

- **R1.** Core authorizes an operation using the same effective policy from which it serves the graph. Active module instances and effective edges come from the backend. The map covers service and module boundaries across Vox, including ingress, dispatch, reads, writes, and projections. Unknown or offline graph state is explicit.
- **R2.** Each relationship declares both the access it requests and the reason it needs that access. Rules are scoped to an authenticated actor, a target, an operation, a registered purpose, and the applicable tenant, instance, and resource.
- **R3.** Vox Agent runs connector tools through Orchestrator. Every connector action requires a specific Orchestrator grant and any downstream grants that action needs. Agent receives only the tool's permitted result. Connecting two nodes grants no additional permissions to their neighbors.
- **R4.** Spotify can read and write its own playback records, scoped to the linked account. Delete requires its own permission. Account linking and Spotify's provider OAuth scopes remain distinct from local storage and assistant access.
- **R5.** Timeline and Pulse mappings are optional, explicit, server-validated relationships. An active mapping runs in the backend. The source connector's storage permission survives removing a mapping.
- **R6.** The canvas identifies the operations on each edge by color and accessible labels. The inspector shows the purpose, resource, account scope, and policy or health status. An animation represents activity on a known edge.
- **R7.** Provider data-use restrictions constrain the effective policy for a destination. User consent cannot grant a prohibited use. Keep live Spotify data out of model inputs and validate the Spotify-shaped flow with synthetic records.

## Planning contract

### Rule declarations and effective edges

**KTD1.** Extend the existing versioned module manifest with typed capabilities or a closely associated descriptor. A connector declares the resources it owns, storage operations it needs, the tools or exports it offers, and the purpose for each. Core owns the registry and the approval policy. Infrastructure modules declare their own capabilities through the same contract. Keep a short human description for the inspector and a typed purpose ID for enforcement. For example, `persist_playback_history` allows operations on owned playback storage and `answer_listening_questions` allows a bounded playback result. A model prompt, free-text justification, or client-supplied purpose confers no permission.

**KTD2.** Use an explicit allow evaluator in greenfield Core. On registration, validate requester and target, supported operations, ownership, purpose compatibility, and any schemas. Unknown, unsupported, and overbroad declarations fail closed. At runtime, derive identity and purpose from the authenticated session and registered handler. Combine the approved rule with the installed handler, tenant/instance binding, user consent or recipe state, and policy revision. Provide a single evaluated rules snapshot for graph projection and enforcement. Per-operation checks still run at dispatch and before protected results or writes cross a boundary. The graph shows which requests *can* be authorized. A particular invocation may still be denied or encounter a service failure. The module registry describes real system boundaries, including unbound components and existing paths awaiting migration. New in-scope handlers bind through the registry, and a coverage check pairs callable handlers with their rules.

**KTD3.** Keep database credentials in Core. Reuse the existing tenant- and module-instance-scoped storage and Postgres row restrictions. Model read, write, and delete as distinct application operations. Read covers get/list and authorized change reads. Write covers create/update/upsert and sync fences scoped to the connector's authorized write resources. Delete covers the current tombstone path as well as any future destructive API. Bind each issued handle to actor, approved purpose, resource and grant revision. Keep raw pool and generic binding-open operations within trusted host code.

### First working relationships

The example shows the end-to-end test environment with synthetic playback data. Live Spotify has narrower permitted destinations under KTD7.

| Directed edge | Access | Purpose and condition |
| --- | --- | --- |
| Vox Agent → Orchestrator | Invoke registered tools | Built-in Vox rule to dispatch model tool requests. Required for readiness of the agent tool feature. Present by default once dispatch is installed and wired. |
| Orchestrator → Spotify account | Invoke `list_playback` | Answer listening-history questions in the fixture environment. Requires the registered action, the account binding, explicit assistant access, and permission to send the source to the model. The action returns a bounded set of approved fields. |
| Spotify account → Database | Read, write | Persist that account's `spotify.playback` history. A separate read-only purpose can serve an authorized playback query. A linked account and effective grants determine the operations shown. |
| Orchestrator → Fortify | Invoke `evaluate_tool_call` | **Proposed.** Ask Fortify for an execution decision on a specific call after Core's authorization check. Requires an approved adapter bound to the tool dispatch path. |
| Spotify account → Timeline | Publish a mapped activity | Opt-in recipe such as `title` and `played_at` into a Timeline entry. Requires a compatible export and input, ownership, consent, and an enabled server recipe. |
| Timeline → Database | Write Timeline entries | Allow the Timeline service to persist its own projection and provenance. |

One complete model request follows **Vox Agent → Orchestrator → Spotify → Database**. Orchestrator checks its Spotify grant and any required Fortify decision before dispatch. Spotify reads through its scoped handle and returns bounded data via the same route. Revoking Agent → Orchestrator blocks model tool dispatch. Revoking Orchestrator → Spotify blocks model access to Spotify, including through generic queries or derived results. Revoking Spotify → Database blocks the stored-record operation even if the tool stays registered.

```mermaid
flowchart LR
    Agent[Vox Agent] -->|Invoke| Orchestrator
    Orchestrator -->|List playback| Spotify[Spotify account]
    Orchestrator -.->|If verified and enabled| Fortify[Fortify adapter]
    Spotify -->|Read and write playback| DB[(Database)]
    Spotify -->|Enabled recipe only| Timeline
    Timeline -->|Write projection| DB
```

**KTD4.** Treat Fortify as an additional, narrowing decision for covered actions. Propose a versioned request containing a trace ID, server-resolved actor and target scope, action, purpose and the minimum action metadata. The response carries allow or deny and a reason code. For a covered call, deny on absence, timeout, invalid result or denial. Fortify cannot grant a missing Core permission or reach connector storage through this rule. Confirm Fortify's actual owner, interface, and coverage of actions before activating its edge. The generic dispatch and storage work can proceed independently.

**KTD5.** Give recipes constrained source outputs and destination inputs. The backend validates fields and types and persists the enabled state under the authenticated account. Within the committed change transaction, record a reference-only delivery for each enabled recipe generation. A worker claims, retries, and acknowledges deliveries. It reads via the declared export, writes a destination-owned projection idempotently keyed by recipe and source, and records source revision and provenance. Revalidate at delivery and commit, including retries after detachment or revocation. Disable stops new projections. Existing rows follow an explicit retention policy. Any model-facing view, aggregation, cache or context injection that includes Spotify-derived data still requires the effective Spotify assistant path and source scope. If an older projection lacks sufficient provenance, exclude it from model access until it can be attributed. Previously disclosed data is outside the revocation boundary.

**KTD6.** Reuse React Flow for layout and the current activity socket for telemetry. Add an authenticated Core topology response with stable node and edge IDs, permission sets, purpose, scope, health, and graph revision. Show separately linked Spotify accounts as distinct instances. A multi-operation wire can show multiple operation colors and text, for example blue Read and green Write with no Delete label. Reserve a distinct color for Delete and use operation labels for calls and projections. The page sends a request to enable or disable an authorized relationship, then renders the returned graph. Reconnect or policy changes refresh the snapshot. Match activity to an effective edge ID and revision and drop stale events. When topology is unavailable, mark access unknown and label any cached snapshot as stale.

**KTD7.** Enforce provider data-use limits by source and destination. Spotify prohibits ingestion of Spotify Content into AI models, and its terms include metadata and user data in the definition. Keep the live Spotify assistant edge absent and block direct, projected, aggregate, and cached Spotify API data from model input, including legacy paths. Test the same contract with synthetic playback records in an isolated fixture. For live Spotify, evaluate local storage and user-facing Timeline separately against permitted use, retention, and disconnect erasure. Keep a separate host-owned erasure capability for the user's disconnect request. [Spotify Developer Policy](https://developer.spotify.com/policy) · [Spotify Developer Terms](https://developer.spotify.com/terms)

## Implementation units

### U1. Make connector storage use declared grants

**Covers R1, R2, R4, R7 · KTD1–3, KTD7**

Extend the greenfield Connections manifest in `src/storage_contract.rs` and the shipped provider declarations, starting with `src/providers/spotify.rs`. Pin the Connections revision in greenfield Core. Add the evaluator in Core, replace hard-coded grants and generic handle issuance in `src/connections/`, and apply operation checks in `src/lib.rs`, `src/records.rs` and `src/changes.rs`. Inventory manual sync, scheduled sync, OAuth callbacks that trigger sync, and file imports. Keep OAuth setup, credential management, and any required account erasure under separate host-owned capabilities.

Migrate active bindings in place, preserving instance identity, credentials, rows, receipts and sync fences. Preserve known provider read/write behavior and deny delete unless explicitly granted. Bump binding generations when permissions change and reuse existing transaction locks. Stop or drain old writers before enforcement. Update `deploy/release.sh` to check policy-version compatibility before its automatic fallback. After activation, recover using a compatible bundle or keep the affected feature unavailable while rolling forward.

**Proof.** Exercise read/get/list and live-shaped Spotify upsert for a linked account. Attempt normal delete and tombstone delete with its read/write-only handle. Try a second account, another tenant, an unrelated resource, unknown purposes, and revoked handles across retries. Confirm relink preserves the account's stable identity and that a stale sync cannot commit after revocation. Simulate a failed release smoke test after migration and verify fallback cannot restart an incompatible writer.

### U2. Wire agent dispatch and close alternate paths

**Depends on U1 · Covers R1–4, R7 · KTD2–4, KTD7**

Start with Desktop text chat through a greenfield Core endpoint using the verified Supabase subject as the tenant. Reuse the model invocation and tool loop from legacy Core's `src/agents/conversation.rs` with a policy-bound tool registry. Register one bounded playback read action in the synthetic fixture. If the model executor stays out of process, use authenticated service calls carrying server-resolved tenant scope. Keep legacy user IDs unmapped until an explicit identity link is verified. Use the same authorization for tool discovery and invocation, with a fresh check even after a tool was listed. Inspect chat, Spaces, voice, direct tool and personal-read endpoints, and context assembly for routes which can read connector or derived data. Migrate them onto the gateway, or disable the affected connector retrieval until they can use it. Include generic Timeline/Span, Pulse, and persisted or cached model context in that cutover. Treat a direct user view as a separate principal with its own rule. Agent tools get no user bearer credentials or raw provider or DB access.

Keep that distinction through delegated commands as well. Legacy `control_desktop_app` can call `list_pulse_measurements`, and Desktop returns the result of its signed-in user API request. Require model-originated commands and their returned results to preserve the agent principal and its policy. Disable data-returning commands that cannot enforce it. `legacy vox-core/src/agents/tools/desktop.rs:170`, `vox-desktop/src/features/desktop-control/execute.ts:139`, and `vox-desktop/src/hooks/use-desktop-control.ts:18`.

Implement Fortify in the same dispatch flow when its contract is confirmed. Keep an unbound Fortify node's inspector explicit if the module is declared before the adapter lands.

**Proof.** Send a model-shaped request through the default Desktop-to-Core route with a Supabase session. Revoke each required hop independently and replay the action through direct and alternate routes. Use provider-shaped fixture rows labeled as live Spotify origin to verify that even consent cannot authorize the model and that delegated Desktop commands preserve the rule while authorized user views still work. Attempt cross-tenant and unmapped legacy-identity calls. For an integrated Fortify adapter, cover allow, denial, timeout, and a result presented for the wrong request. The provider handler receives no call on denial.

### U3. Execute an optional Timeline recipe

**Depends on U1 · Covers R1, R2, R5, R7 · KTD5, KTD7**

Start with a synthetic playback timestamp and title mapped to Timeline. Extend Core's transactional change log with durable recipe deliveries under KTD5. The current bounded change inspection method is insufficient for delivery. Authorize the source export and destination separately and preserve enough provenance to gate future model reads. Register Pulse against the same contract. Its edge becomes effective when a backend consumer is installed and an authorized mapping exists. Offer valid local recipes as drafts for explicit submission. A local draft alone grants no access.

**Proof.** An installed Timeline with no recipe receives no Spotify data. Enabling a valid recipe projects a playback once. Invalid fields, mismatched types, unrelated instances, and retries after detachment fail safely. Process over 100 changes and restart between projection and acknowledgement. Confirm stale revisions cannot overwrite newer projections and Spotify can still sync after detachment.

### U4. Make the canvas render Core's topology

**Depends on U1 for the contract · Covers R1, R5, R6 · KTD6**

Expose an authenticated topology route through the greenfield connector API. Update Desktop routing in `src-tauri/src/sync_client.rs` and graph consumption in `src/components/setup/`. Preserve local layout preferences. Render effective edges exclusively from Core, including new ones as U2 and U3 land. Keep account and module status independent of grants so revoking one can remove an edge while its node still explains the relationship. Publish which scopes and runtimes are covered. Show a partial map until the applicable legacy paths are gated or migrated. Keep availability and failure details in node or edge state. Attach the authorized edge ID, operation and policy revision to new activity messages and emit committed-write activity after the transaction succeeds.

**Proof.** An authorized backend edge appears with the right scope and legend. Revocation removes it and retained activity cannot recreate it. A stale response, wrong-account update, unavailable server, unsupported client response, or failed link yields an explicit UI state. Keyboard and screen-reader users can inspect the same operations and purpose.

### U5. Extend coverage across the running Vox system

**Depends on U1–4 · Covers R1–3, R6 · KTD1–2, KTD6**

Inventory the deployed entry points and their service-to-service calls. Register and enforce the remaining meaningful boundaries, including other providers, chat and voice ingress, model calls, installed modules, and downstream writes. Represent connector calls to external provider APIs where they cross that boundary, with independent provider operations and purposes. Back each registered edge with an actual handler, and each in-scope handler with a rule, including service principals and verified external ingress. Keep the Spotify slice usable as more paths move over. The release that presents the page as the full system map requires coverage of the deployed inventory and retirement or gating of legacy bypasses.

**Proof.** Compare the deployed route inventory with the topology registry and trace one representative request per entry point to its downstream actions. Removing a required binding denies the affected work. Attempt to register an active edge without a matching handler and verify validation rejects it.

## Verification contract

- Run the greenfield Rust storage and API integration suites against disposable Postgres, extending `tests/storage_e2e.rs` and the connector API activity tests. Exercise migrations against pre-change bindings and the normal sync/import routes.
- For each effective edge type, check both directions of the invariant in one fixture. A valid, compatible action has the corresponding effective edge. An absent permission denies the action even when a stale client, queued job, replay, direct endpoint, or older model tool requests it.
- Verify U2–U4 together with fixture Spotify data across Desktop, the deployed runtime's supported agent entry points, and the recipe worker. Exercise the built-in agent link, two Spotify accounts, read/write with delete denied, each revoked hop, optional Timeline activation and removal, and Fortify when integrated. Confirm the canvas reflects backend decisions and generic Timeline/Pulse model queries cannot recover revoked Spotify data or derived counts.
- Check the Desktop build and a rendered canvas for permission colors, labels, keyboard inspection, invalidation, and degraded/offline state.

## Definition of done

The runtime authorizes every covered relationship through Core policy and the canvas shows those same relationships. Synthetic playback passes the model-to-storage flow, denies delete and alternate retrieval paths, and supports an optional Timeline recipe. Live Spotify data stays outside the model path. New connector capabilities can reuse the manifest and registry without adding provider-specific graph rules. Fortify is effective only after its adapter is verified at dispatch. The full Vox system map is complete when U5's deployed inventory is represented and legacy bypasses are gated or retired.
