# Vox Core

Core is the backend behind Vox conversations, saved meetings, Connections, and Timeline. It authenticates requests, runs allowed assistant actions, syncs linked accounts, and stores meeting and activity records in tenant-scoped Postgres storage. Desktop uses its HTTP API, while [Bridge](https://github.com/vox-suite/vox-bridge) hands live voice turns to Core.

## Get started from source

Use the Rust toolchain listed in the [Oracle workflow](.github/workflows/oracle.yml). From this checkout, run:

```sh
cargo check --locked
cargo test --locked --lib --bin connector-api
```

The commands above check Core without a live tenant or provider account. For an isolated integration run, put checkouts of [Bridge](https://github.com/vox-suite/vox-bridge) and [Shared](https://github.com/vox-suite/vox-shared) beside Core at the revisions pinned in the [Oracle workflow](.github/workflows/oracle.yml). With Docker and Docker Compose running, execute from Core:

```sh
bundle_dir=$(mktemp -d)
bash deploy/build.sh ../vox-bridge ../vox-shared "$bundle_dir"
bash deploy/verify.sh "$bundle_dir"
```

This builds Core and Bridge and verifies them with Supabase Postgres and authentication fixtures. The default bundle target is Linux ARM64. Set `VOX_RELEASE_PLATFORM=linux/amd64` on the build command for an x86-64 Docker host.

To run an API that Desktop can sign in to, use a development Supabase project, apply the [database migrations](supabase/migrations), and configure the owner and runtime roles described in [Storage boundary](#storage-boundary). Export the settings below, then start the API and check readiness:

```sh
cargo run --locked --bin connector-api
```

```sh
curl --fail --silent --show-error http://127.0.0.1:8787/health/ready
```

## API and connector configuration

Set the storage, Supabase Auth, and connector encryption settings to start the API. Add provider settings for the accounts you want to use.

| Environment | Value |
| --- | --- |
| `VOX_STORAGE_ADMIN_URL`, `VOX_STORAGE_RUNTIME_URL` | Owner and restricted runtime Postgres connections |
| `VOX_CONNECTOR_KEY` | A stable random 32-byte key encoded as 64 hex characters |
| `VOX_SUPABASE_URL`, `VOX_SUPABASE_ANON_KEY` | The Supabase Auth project used by Desktop |
| `SPOTIFY_CLIENT_ID`, `SPOTIFY_REDIRECT_URI` | Spotify application client ID and exact registered callback URL. Production uses `https://api.callvox.in/v1/connectors/spotify/callback`. The `/v1/connector-accounts/spotify/callback` path also works for existing configurations. |
| `PSN_CLIENT_ID`, `PSN_CLIENT_SECRET`, `PSN_REDIRECT_URI` | Optional Sony client override. Without it Core uses the PlayStation browser sign-in flow. |
| `VOX_CONNECTOR_BIND` | Listen address, defaults to `127.0.0.1:8787` |

Set Desktop's `VOX_CONNECTOR_API_URL` to this server, or route `/v1/connector-accounts` and its subpaths to it at Desktop's existing Core origin. Spotify redirects to the connector server. Desktop polls the authenticated setup and account status. Core verifies the Supabase session, resolves the tenant, and isolates each account's sync. Manual sync results and timestamps persist in Postgres.

The credential and pending setup tables remain private to Core. Core schedules Spotify refreshes every 15 minutes and daily refreshes for linked GitHub, Google Calendar, and DevRev accounts. Spotify pages backward to the previous completed sync and persists progress after each page. Disconnect with data removal is tracked separately. Spotify requires deletion of a user's personal data on disconnect before rollout. [Spotify Developer Policy](https://developer.spotify.com/policy)

## Connections permissions and Vox Agent

See [the module architecture](docs/module-architecture.md) for connector registration and how inputs, exports, and scoped permissions work.

Desktop reads the authenticated `GET /v1/connector-accounts/topology` endpoint for effective permission edges. The response labels this slice as partial while other Vox runtimes move onto the shared policy. Spotify's playback handle has read and write permissions. Deleting a record requires a separate grant.

Set `VOX_AGENT_MODEL` and its server-side provider key (`GEMINI_API_KEY` for Gemini or `OPENAI_API_KEY` for OpenAI) to enable the Vox Agent text entry point and its Orchestrator edge. Agent discovers the connector functions permitted by the saved contract. Selecting a GitHub account enables its activity projection. Selecting Spotify enables a date-range query whose results Core displays directly.

## Personal memory

[Personal memory](docs/personal-memory.md) lets owners manage saved preferences and notes in Connections on desktop and under Library → Connections on Android. Set `VOX_MEMORY_ENABLED=1` to enable setup and writes. General text chat also needs a configured agent, `VOX_MEMORY_CHAT_ENABLED=1` and the owner’s permission. Signed-in app calls additionally require `VOX_MEMORY_VOICE_ENABLED=1` and permission for each call. Spoken recall displays the saved detail on screen. Set `VOX_MEMORY_PILOT_ACCOUNTS` to invited account UUIDs for a controlled pilot. An empty list pauses agent access. Unsetting the variable removes the cohort restriction. Existing owners can still review or erase memories after the feature flag is turned off.

## Calendar, Gmail, and DevRev accounts

Google Calendar pages through the primary calendar's sync window. A cancellation withdraws the linked Timeline entry, and a later confirmation restores it. Gmail pages through message metadata on the first sync, then uses mailbox history to refresh changed messages. Both connectors resume interrupted pages using an account-scoped checkpoint. Configure the Google OAuth application with the redirect
`https://api.callvox.in/v1/connectors/google/callback`. The two connectors
request their scopes separately. Google may require consent screen approval
for the account and scope.

DevRev uses a per-user personal access token entered in Desktop and encrypted
by Core. The connector reads work created by and assigned to the linked user. It does not create or update work. Replace the token
in Desktop when it expires.

## GitHub, Steam, and YouTube

- GitHub accepts classic tokens with repository access and fine-grained tokens
  with Contents and Pull requests read permissions. Private organization
  repositories require organization authorization. Choose repositories in
  Desktop. Core backfills the linked user's reachable commits and authored PRs
  and refreshes daily. It stores titles, dates, links, line counts, and comment
  counts, with code and patches excluded from storage.
- DevRev backfills issues from the last 12 months that were both created by
  and assigned to the linked user. It stores the issue ID, title, description,
  and source timestamps, and refreshes the list daily.
- Link each source to Timeline in Connections to project its allowed fields
  into Timeline entries.
- Steam uses OpenID and the official Steam Web API. Set
  `STEAM_CONNECTOR_REDIRECT_URI` to
  `https://api.callvox.in/v1/connectors/steam/callback` and store
  `STEAM_WEB_API_KEY` in Vox Secret Manager. The user must share Game details
  and playtime for sync.
- YouTube imports Google Takeout's `watch-history.json`. Choose JSON for
  history when requesting the export.

Core only emits canvas activity after a record changes and the database
transaction commits. Re-importing unchanged records does not emit a write event.

## Storage boundary

Apply the migration using the database owner, then give a separate backend login membership in the `vox_storage_runtime` role. Use direct or session-mode Postgres connections. Keep both database credentials in Core. Connector code receives only a scoped Rust storage handle.

A manifest declares the resource fields and their version. Provision it through trusted host code before issuing grants. The host derives the tenant and instance scope for every operation. Additive upgrades can add optional nullable fields. Writes commit the record, retry receipt where applicable, and change reference together. Core dispatches committed changes through module links to downstream consumers such as Timeline.

Integers and exact decimals use strings in the JSON contract. Decimals are limited to the precision supported by Rust Decimal. PostgreSQL timestamps have microsecond precision, so inputs with smaller nonzero fractions are rejected. A delete keeps a tombstone and reserves the provider key.

## Oracle releases

The [Oracle workflow](.github/workflows/oracle.yml) builds Core with the pinned
Connections library and builds Bridge with its pinned Shared database crate.
It validates the release against isolated Supabase Postgres before uploading a
bundle. CI uses a local Auth fixture and signs a synthetic Twilio webhook.
The storage test checks CRUD, a retried write, and tenant isolation.

Use an Ubuntu host with Docker Compose v2.20 or newer and Python 3. Select
`linux/amd64` for an Oracle E2 Micro VM or `linux/arm64` for Ampere A1. The release
uses the linked `vox-core` Supabase project with the session pooler. Bridge and
Core verify the pooler with the included [Supabase CA](https://supabase.com/docs/guides/platform/ssl-enforcement).

Deploy a verified Core revision to the Mumbai AMD64 VM by updating the
deployment branch from that revision:

```sh
git push origin HEAD:refs/heads/deploy/oracle
```

The `Vox Oracle release` workflow builds and verifies the release, retrieves
runtime credentials from Google Secret Manager, and switches the VM to the
new bundle after its health checks. After any of the new provider accounts
exist in production, use a Core revision that recognizes them for a rollback. A rejected non-fast-forward push needs
the deployment branch changes reconciled locally before retrying.

Configure the `oracle` GitHub environment with `VOX_SSH_TARGET` as a variable
and `VOX_SSH_KEY` and `VOX_SSH_KNOWN_HOSTS` as secrets. Verify the host key
before pinning it. Supply the public settings in
[the example](deploy/stack.env.example) as GitHub environment variables.
Set `GCP_WORKLOAD_IDENTITY_PROVIDER` and `GCP_SERVICE_ACCOUNT` for the release
workflow. Grant that identity access to the named Secret Manager entries
used by [the deployment script](deploy/gcloud-env.py).

The workflow reads secrets from `vox-agent-507800` after the verification job.
The Oracle Agent uses Gemini 3.1 Flash-Lite by default. The workflow loads
`GEMINI_API_KEY` into Core’s private environment. Set `VOX_AGENT_MODEL` to
override the model.
It sends the verified bundle and separate private environment files over SSH.
The deployment serializes releases, applies versioned migrations, and checks
both services before switching the current bundle. Keep database backups and
the stable `VOX_ORACLE_DATABASE_SECRETS` key independently of the VM. Keep
schema changes compatible with the previous release for rollback.

Core and Bridge bind published ports to loopback. On the Oracle host, install
[the Caddy config](deploy/Caddyfile) to serve Core and the Twilio endpoints over
HTTPS at `api.callvox.in`. Build Desktop with `VOX_AUTH_MODE=supabase` and
`VOX_CONNECTOR_API_URL` set to Core's HTTPS origin. Set the Twilio
voice webhook to the Bridge origin plus `/twilio/voice`. The Bridge proxy must
forward WebSocket upgrades on `/twilio/media`. Keep Postgres off the public
network. Provider callbacks need their registered HTTPS URLs before enabling
their credentials.

### Meeting discovery and tasks

In Desktop, enable recap or transcript access separately in Meetings under Connections. Ask Vox in English or Hinglish. For example, ask “How did our launch decision change across meetings?” or “Kaun se blockers baar baar aaye?” Comparisons need references from two different meetings.

Core also serves read-only MCP over Streamable HTTP at `https://api.callvox.in/v1/mcp/meetings`. A trusted client must supply a current Vox bearer token. This is a full account credential, so keep it private. The endpoint only exposes `search_meetings` (topic, optional source, from, until and timezone) and `ask_meetings` (question and optional timezone). Both follow the same sharing settings. No external client is enabled automatically.

To evaluate production retrieval, set VOX_ACCESS_TOKEN in a private environment and run `python3 scripts/evaluate_meetings.py < cases.json`. Use a local JSON array like `[{"arguments":{"topic":"launch"},"expected":["<meeting UUID>"]}]`. It reports hit rates, recall and end-to-end retrieval latency. Use independently labeled cases to assess relevance. Keep personal fixtures out of git.

Tasks accepts manual entries and suggestions from Vox. Saving a fresh recap suggests evidence-backed commitments assigned to you. Missing deadlines default to seven days after the meeting start. Unconfirmed suggestions expire at the deadline, including while Desktop is closed. Confirm in Tasks or tell Vox “Confirm send proposal” using a unique title. The agent needs recap access to see meeting tasks. Confirmed tasks stay open until completed.

For an explicit historical review, POST `{"include_unknown":true}` to `/v1/connector-accounts/tasks/from-meeting/{meeting_id}` with the user's Vox authorization. Core reads the saved recap, skips stale analysis, other owners and actions without evidence, and preserves prior task decisions on replay. Use false to restrict the import to personal commitments. Unknown owners use the meeting_unassigned origin. Original deadlines apply, including expiry.

### Personal recap v3

The Desktop request uses `detailed=true`. Core validates the structured model response against [the v3 contract](src/agent/recap-v3.schema.json) and resolves chronological turn numbers to existing segment IDs. The canonical meeting has one normalized text per segment. Transcript and summary search projections are derived from it. The narrative uses ordered sentences with context, decision, question or blocker semantics and a paragraph flag. Performance observations, replies and tips require supporting turns. Older callers can still request v2.

Task API v2 always assigns tasks to the authenticated account. Manual tasks are confirmed. Chat, voice and personal meeting commitments create suggestions. Day event is reserved for future ingestion. Source and assignee are independent. Uncertain historical suggestions retain their original review state. Self-commitments must reference mic speech with first-person commitment language and pass echo checks. Named assignments must pass alias validation. Task keys for new v3 captures are anchored to evidence rather than translated wording.

## Home briefing

Desktop requests `POST /v1/connector-accounts/home` with a bearer token and `{"timezone":"Asia/Kolkata"}`. The Home node reads the signed-in account's active tasks and authorized Timeline sources. The database aggregates all events since local midnight and the next 24 hours, including the next scheduled item per source. A connector must publish to Timeline to participate.

Gemini 3.1 Flash-Lite selects up to three facts, their order, a component for each, and the overall layout. It receives counts, source keys and times. Titles stay out of the model request. Core resolves all displayed values from current records. The model cannot supply raw HTML, links or actions. The response identifies whether the agent or the fallback selected the highlights.

Use `GEMINI_API_KEY` or the existing `VOX_MEETINGS_GEMINI_API_KEY`. Without a key or valid plan, Core ranks the available facts locally. The account-scoped cache coalesces concurrent requests, reuses unchanged plans and allows one generation attempt per three hours per API process. A restart or another replica has a separate cache. No scheduled work runs for closed desktops. Apply the Home activity migration before deploying Core.

## Personal task checklists

Apply the task checklist migration before running Core. Configure the Vox agent to enable automatic planning. Manual checklist edits work without a model.

- After a meeting recap is saved or reviewed, Vox can break down the user's own commitments when summary access is enabled. The planner receives action titles and notes. Transcript access is unnecessary.
- A successful DevRev account sync or assigned-work read schedules planning. An authenticated MCP client can also call `sync_devrev_tasks` at `POST /v1/mcp/devrev` with the linked account's `instance_id`. Sync must be enabled. Vox checks the 12 most recently modified assigned issues and tickets and up to five timeline entries per item. New suggestions require open work modified within 14 days.
- Vox sends selected work details and comments to the configured model. Each source has a stable task key. A changed source can add steps or mark an existing step done using a supporting quote. Manual checkbox choices take precedence. The user controls the parent task's status.
- Submit `{"add_subtask":"Notify QA"}` or `{"subtask":{"id":"<step UUID>","done":true}}` to `POST /v1/connector-accounts/tasks/{id}`. Each task supports up to 24 steps.

## Task effort

Core estimates remaining hands-on time for new suggested and confirmed tasks after task writes. Loading Tasks schedules a background pass for existing gaps. The account's configured Vox agent receives batches of up to eight tasks with relevant examples from the same account. Completed tasks and user-provided estimates are context, never measured work time. Where allowed, Core adds linked meeting summary excerpts and matching stored DevRev work. It does not read meeting transcripts for estimation.

The task response exposes `remaining_minutes` and `effort_sources`. A nonempty source list marks a Vox estimate. Posting `{"remaining_minutes":45}` pins a manual estimate, and `{"remaining_minutes":null}` returns to automatic mode. Editing a checklist or description invalidates automatic estimates. Manual estimates survive replanning. Updates use revision checks to preserve changes made while the model was running.

See [Actions storage and deployment](docs/kram.md) for the private capture node and public key configuration.
