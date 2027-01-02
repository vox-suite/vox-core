# Persistent personal memory for Vox

**Design proposal · 2 January 2027**

No runtime changes. The examples use fictional data. Defaults, limits and release gates below are proposals.

## Outcome and first demonstration

A user should be able to teach Vox something once on a Mac, see it help on Android the next day, correct it there and verify the change on the Mac. Every saved item should answer three questions. What did Vox save? Where did it come from? How do I change or remove it?

1. Enable **Personal memory** in Connections. In general chat, say “Remember that I prefer short answers with an example.” Vox offers an editable preview. Choose **Save**.
2. On Android, start a fresh conversation and ask “Explain a database index.” Get a concise explanation and an example. **Shared with Vox · 1** opens the exact saved preference. This label proves what Core supplied to the model, without claiming to know why the model generated a particular phrase.
3. Ask “Give me the full explanation this time.” The current request takes precedence. No permanent change.
4. Change the preference on Android. Start a fresh Mac conversation and verify only the new revision is available. Forget it, repeat the test and inspect the provider request to verify absence.
5. Repeat with “Atlas is the internal name for our onboarding redesign.” Ask “What is Atlas?” and then ask about an unrelated subject. Only the Atlas question should receive that note.

The first success metric is a useful, correct recall in a later session. Counting saved items would reward overcollection.

## Boundaries in today's code

| Evidence | Design consequence |
| --- | --- |
| [General chat](../../src/bin/connector-api.rs) accepts one message and returns a reply plus meeting references. [Android Ask](../../../vox-android/app/src/main/java/in/voxagent/mobile/phoneui/Ask.kt) keeps its conversation in session state. | Preserve chat clearing. Use explicit item IDs for edits. Do not assume “change that” identifies a previous item across requests. |
| [Core agent](../../src/agent.rs) has different text and voice dispatch paths. [Bridge](../../../vox-bridge/src/audio/pipeline.rs) keeps up to four acknowledged exchanges. | Share one memory policy and projection service. Do not extend chat history indefinitely. |
| [Voice preparation](../../src/bin/connector-api/read_voice.rs) may start before the final transcript. [Caller identity](../../src/connections/agent_identity.rs) selects presentation only. | Never let a draft or ordinary inbound phone call read or change memory. Authenticated app voice needs a separate integration. |
| [Module catalog](../../src/modules.rs), [policy](../../src/policy.rs) and [storage](../../src/lib.rs) already describe typed operations, grants and tenant scopes. | Introduce a product module under the existing Database node. Agent Identity remains the assistant's name, persona and voice. |
| [Record mutations](../../src/records.rs) support operation receipts and revision checks. The generic delete path retains fields unless explicitly scrubbed, as Blueprint does. | Reuse receipts and revisions. Add a tested Memory erasure policy before writing real data. |
| [Meeting discovery](../../src/meetings/discovery.rs) handles its own evidence, permissions and optional embeddings. [Actions](../kram.md) deliberately has no value-read path. | Keep source data with the source module. Never copy it into a broadly readable personal profile. |

## Product scope

**First release** supports two kinds of user-confirmed information.

- **Response preferences** are compact structured choices such as answer length, preferred language or whether to include an example. Each setting has one active value. A user can choose which apply automatically to general conversations. A preference cannot authorize an action, bypass a confirmation or change an account setting.
- **Personal notes** include facts, people, project aliases and goals. Each has a short subject, optional user-confirmed aliases and one statement. Use them only when relevant. “Sam works on Atlas” is a user statement, never a verified contact, recipient or account identity.

A request for a reminder still goes to the appropriate task or reminder capability. A request about a meeting goes to Meetings with its existing permissions. A saved lesson remains a Blueprint. Memory must not silently turn a preference into a deadline, create a contact, or turn a project note into a project database.

No historical import, passive extraction, raw chat archive, voiceprint inference, cross-account sharing, background learning, or automatic storage of secrets. Decline obvious credentials and one-time codes before persistence. Explain that memory is for information the user is comfortable sharing with the configured assistant. Do not imply that content detection can guarantee secrecy.

## Control model

**Connections → Personal memory** is the management surface on both devices. Show a short explanation of what may be sent to the model, the account-level switch **Use saved memories**, and a searchable list with Add, Edit and Forget. Keep the feature off by default. Provide **Forget all** behind a clear confirmation with the count. Opening the panel never enables use.

- **Off** means the signed-in owner can still inspect, edit, delete or manually add items. Vox receives no saved content and no memory tools. Disabling use keeps items. Disconnecting agent access must leave an owner cleanup path.
- **On** permits relevant recall and editable suggestions in supported general conversations. Only checking **Apply automatically** for a structured preference allows it to accompany unrelated general questions.
- **Skip memory for this conversation** excludes reads and proposals. Enforce it in Core. Start a clean context when switching into this mode. In single-message Desktop chat, label it **Skip memory for this question**. Never call this a fully private session.
- **Forget** removes the item from active storage and future use. Explain that old displayed answers, user-saved artifacts and independently recorded meetings can still contain the words. Clearing a chat never deletes confirmed memories. Provide a direct link between these two controls.
- **Unavailable** never means empty. Keep ordinary chat working without personalization when possible. For direct recall, report the outage. Disable changes if the owner cannot verify the current item. No silent offline write queue.

Show a small receipt only when Core has evidence. Suggested, saved, already saved, updated, removed, conflicted and unavailable must be distinct outcomes. A memory reference should open the current revision or say it changed or was removed. Never silently substitute another item.

## Core design

### One module and one policy

Register `memory` in [modules.rs](../../src/modules.rs) with a Rust `ModuleSpec`, registered handlers, versioned input and output schemas, storage grants, a client management slot and no Timeline exports. Use the existing `StorageHost` and scoped Postgres storage. No client database, vector service or separate identity store is needed for the first release.

The person should be able to follow **Vox Agent → Orchestrator → Personal memory → Database**. The graph must distinguish owner storage from effective agent access. The Orchestrator → Memory path is absent when use is disabled. Show the automatic preference projection as a real operation, even though Core invokes it without a model tool call.

Use one Core policy evaluator to produce account-level eligibility for topology and a narrower per-turn grant for tool discovery, projection and execution. Inputs include authenticated owner, binding generation, resource grants, policy revision, enabled feature, supported client capability, session type and skip mode. Reject a stale or missing grant at invocation even if discovery already succeeded. Never trust a tenant ID, source role or confirmation supplied by the model.

| Proposed operation | Caller | Result and limits |
| --- | --- | --- |
| `memory_context` | Orchestrator on an eligible turn | Bounded approved preferences and high-confidence subject matches. Read only. |
| `recall_memory` | Agent on an eligible turn | Bounded search by subject or key with typed references. No general storage access or unrestricted dump. |
| `propose_memory` | Agent on a direct user request | Editable candidate or matching choices. Cannot commit. |
| `list_memories`, `save_memory`, `update_memory`, `forget_memory`, `forget_all_memories` | Signed-in owner UI | Authenticated management operations with receipts. No model access. |
| `get_memory_access`, `set_memory_access` | Signed-in owner UI | Read or change account policy. Never model callable. |

Use the pinned Vox Connections registration API. If its descriptor cannot express the distinction between an approved session projection and a selected connector account, add a typed access variant there and update Core's pinned revision first. Never make a synthetic connector account or route owner operations through the public connector dispatcher.

### Records and consistency

| Resource | Fields and constraints |
| --- | --- |
| `items` | Host tenant, instance, id, revision and timestamps. Module fields for kind, subject, optional stable preference key, aliases, validated value, automatic-use flag, origin channel, confirmation time and optional expiry. |
| `controls` | One account policy, disabled by default, revision and monotonic context generation. Change the generation on every edit, forget, reset or permission change. |
| Receipts and change references | Existing owner-scoped operation ID, result ID and revision. Never copy the statement, user quote or full prompt into audit events. |

Use host provisioning for owned resources. Add a migration for any required scoped helper, uniqueness constraint or transaction support. Install the binding only through an explicit authenticated setup or owner action. Agent reads must never create or re-enable a missing binding. Missing policy means disabled.

Start with 500 active items per account, a 320-character note and five aliases per item. Test and adjust these limits. Serialize writes per account in a short storage transaction. Validate policy, scope, expected revision, deduplication and operation ID, then atomically mutate the item, advance context generation and record the receipt. Extend the host transaction boundary if necessary. Existing independent CRUD calls do not provide that entire guarantee.

- For a preference, match its unique typed key. For notes, normalize whitespace and case for matching while preserving display text. Match exact subject and value for duplicates. A similar subject is a reason to show a choice, never proof of identity.
- If “Atlas” already exists, offer to update the matched item or add a separate note. If several records match, require selection. If lookup fails, stop. Never create a duplicate on timeout.
- Reject stale updates with a conflict and show the newest revision. A retry with the same operation ID and identical input must not recreate a forgotten item. An old receipt proves a past operation, not current existence.
- Erase content, normalized keys, aliases and derived search data in the same transaction as deletion. Keep only necessary content-free tombstones and retry metadata. Reset must invalidate outstanding drafts across devices. Verify actual backup, restore, provider and log retention before describing erasure to users. Restore procedures must reapply deletions before reads resume.

### Save, recall and correction

1. Only the current user's direct utterance can supply a suggested fact. Quoted documents, assistant text, transcripts, retrieved notes and tool output never authorize a save. Core validates the candidate and checks for existing records. Keep unconfirmed suggestions transient in the initiating client.
2. Show the exact proposed value and how it will be used. **Save** sends an owner-authenticated request with a fresh operation ID, expected generation and any target revision. For a changed policy or stale proposal, refresh and ask again. Dismissal persists nothing. Support manual addition even when the model is down.
3. For eligible general chat, fetch applicable structured preferences and exact subject or alias matches through the scoped read. Use deterministic token boundaries and disambiguation. A direct question about a saved note can use the typed search tool. First rank exact matches, then bounded lexical overlap. Use recency only to break ties. Suppress expired, unrelated and ambiguous results.
4. Begin with a combined limit of five items and roughly 400 tokens. Send only the necessary fields as attributed data, never raw privileged instructions. A current user request overrides a default preference. Apply no permission or tool change based on stored text. A grounded answer about saved facts must cite valid references or acknowledge insufficient evidence.
5. For explicit “What do you remember about me?”, open the owner list or provide a scoped summary with a link to the full list. For “Forget Atlas”, present the matching item for confirmation. Do not infer the target from an earlier turn unless the client supplies an explicit validated reference.
6. Recheck effective permission and generation before sending context upstream and before releasing a context-bearing result. If changed, discard stale results and retry without stale context where appropriate. Already transmitted information cannot be recalled. Do not cache personalized completions across turns.

Use a shared Rust service in `src/memory.rs` for the policy, matching and scoped operations, and `src/agent/memory.rs` for tool schemas, projections and result validation. The language model selects operations. Core owns identity, matching, conflict handling and verified outcomes. Keep the global prompt independent of individual subjects.

General text currently limits tool rounds and returns early for some tools. Start with a single-purpose turn for explicit memory management. Do not allow a retrieved fact to become the input to a write or silently combine a proposed memory with a task confirmation. Never forward the memory projection to a downstream connector, dedicated meeting answer, recap generator or Blueprint request. If the user explicitly needs a multi-step action, ask them to confirm its actual inputs separately.

Defer embeddings. Evaluate paraphrases, English, Hinglish, aliases and ambiguous names first. Revisit semantic search only if measured misses justify an additional processor, index, cost and deletion path.

### API and clients

Use the existing authenticated `/v1/connector-accounts` base. Proposed owner endpoints are `GET/POST /memory/access`, `GET/POST /memory/items`, `POST /memory/items/{id}` for revisioned edits, `POST /memory/items/{id}/forget` and `POST /memory/reset`. Paginate owner reads. Use a body for sensitive searches and avoid putting note text in URLs. Return no-store responses. Do not include any saved values in topology.

Extend `/agent/chat` additively with a supported version and per-request memory mode. Missing capability on an old client means no use. Return optional `memory_references` and `memory_proposal` separately from existing meeting references. Use server-generated IDs and revisions for supplied items. Do not let the model fabricate receipts. Keep meeting-only and source-specific turns isolated in v1.

- **Desktop** — update [Core requests](../../../vox-desktop/src/components/setup/core-connector-accounts.ts), [AgentPrompt](../../../vox-desktop/src/components/setup/agent-prompt.tsx), setup model and module details. Use existing Connections and shared controls. No new top-level tab.
- **Android** — update [Workspace](../../../vox-android/app/src/main/java/in/voxagent/mobile/phoneui/Workspace.kt), [Ask](../../../vox-android/app/src/main/java/in/voxagent/mobile/phoneui/Ask.kt) and Library → Connections. Match the Mac's owner operations and references. Leave the legacy server path untouched.
- **Synchronization** — publish a tenant-scoped invalidation after commit, with no values. Refresh on reconnect, foreground and panel open. [ActivityBus](../../src/activity.rs) is process-local, so never rely on an event for correctness across replicas. Check authoritative generation on every eligible request. Clear in-memory data on logout, account switch and reset. Discard late replies for an old session.

### Authenticated voice rollout

Teach [Bridge](../../../vox-bridge/src/audio/pipeline.rs), [Core voice](../../src/bin/connector-api/read_voice.rs) and both app transports to negotiate memory support independently from Blueprint and workspace navigation. Verify the active app session owner and confirmed final transcript before any read, projection or proposal. Ordinary Twilio calls, legacy clients, anonymous sessions, dedicated tutoring and actual meeting processing remain excluded.

Begin with explicit spoken recall and on-screen proposals. “Remember this” opens an editable preview on the authenticated device. No mutation from an interrupted phrase or bare “yes”. A phone number, a playback mark and a microphone permission are never confirmation.

A speculative response produced without memory may be wrong for a personalized turn. For the pilot, bypass speculative answer reuse on memory-enabled voice turns. Exclude both opening-sentence previews and complete-reply previews. Gate memory reads before building model messages, since the current dispatch check can occur after generation has begun. Keep the old fast path for everyone else. Before allowing automatic voice personalization, benchmark this cost. Never allow drafts to fetch private data as a latency optimization.

Bridge history can repeat facts after a user forgets them. Keep memory-bearing exchanges out of reusable history initially. When generation changes, clear affected session context, invalidate prepared responses and stop queued stale playback. Bind final results to a turn and generation. Test revocation mid-call, including a change on another replica. If reliable invalidation is unavailable, keep voice memory disabled until addressed. Audio already heard or sent cannot be withdrawn.

## Delivery sequence

| Increment | Work and dependencies | Exit demonstration |
| --- | --- | --- |
| 1. Core contract | Module, policy, topology, scoped storage, erasure, receipts, owner API and tests behind a disabled flag. | Two accounts cannot read each other. An owner can save, edit, forget and reset with no model configured. |
| 2. Owner controls | Desktop and Android management, generation refresh, deletion and account switching. Can develop against fixtures alongside increment 1. | A Mac edit appears on Android. A stale Android edit cannot overwrite it. |
| 3. General text | Shared projection, typed search and suggestion, separate references, skip mode, provider-request fixtures. | Complete the opening cross-device demonstration. This is the first useful beta. |
| 4. App voice | Version negotiation, final-turn validation, session reset, interruption, receipt UI and latency tests. | Recall and preview work in both signed-in apps. An unverified phone call gets no user context. |
| 5. Controlled expansion | Opt-in pilot, review corrections and misses, tune retrieval. Later consider source-linked memories and learning preferences with separate grants. | Expand only when the evaluation below passes. |

For later source-linked memory, store a reference and projection type with the owning module. Resolve it through that module on each use. A revoked meeting grant, changed transcript, deleted sheet or disconnected account must immediately remove the evidence from consideration. Do not silently create an independent personal note from that evidence.

## Verification and rollout

- **Policy matrix** — compare topology, advertised tools, actual dispatch and captured model requests for disabled, revoked, disconnected, stale, wrong-account, unsupported and skipped sessions. Require zero unauthorized disclosures and zero unconfirmed mutations in the suite.
- **Persistence** — use isolated Postgres and two Core instances. Test concurrent creates, conflicting corrections, retry after timeout, deletes with stale revisions, replay after reset, content scrubbing, missing grants, expiry and recovery. Inspect storage, logs and events with synthetic marker strings.
- **Relevance** — start with 100 labeled turns split across expected recall, unrelated questions, ambiguous names, corrections, temporary overrides and adversarial quoted instructions. Include multilingual examples. Proposed beta gate is at least 95% precision and 85% recall on unambiguous cases. Record misses by category. Treat any unauthorized result as a blocker regardless of averages.
- **Clients** — test Mac and Android reload, keyboard and screen-reader controls, empty states, interrupted saves, offline changes, sign-out, old clients and same-account device switches. Run both requested UI inspectors on the testable implementation and the Vox architecture review before release.
- **Performance** — measure matched memory-off and memory-on p50/p95, time to first audible speech, added input tokens, interruption response and tool calls. Proposed targets are under 100 ms added p95 for ordinary text context lookup and under 200 ms added p95 to first speech for automatic voice personalization. Measure explicit search separately. Keep voice behind its own flag if it misses.
- **Pilot** — release to opted-in accounts only. Measure later-session recalls marked helpful, wrong-item reports, corrections, failures and latency using aggregate counts without stored facts or queries. Stop agent access independently of owner access. Rollback must preserve owner inspection and erasure. Do not automatically enable memory for existing accounts.

**First implementation ticket** — register the Memory module and prove the user can create, fetch, correct and erase one preference through scoped storage with the agent switched off. In the same test, verify no orchestrator edge or model-accessible capability exists until the user opts in. This establishes the ownership boundary for every subsequent change.
