# Backends + config

Pluggable multiplexer + mail. Spine targets traits, not concretes.

## Matrix

| Role | Trait | Default | Stubs |
|------|-------|---------|-------|
| Multiplexer | `toron_plane::backend::Backend` (re-export `MultiplexerBackend`) | auto = rex-first + hc fallback (both planes always compiled in toron-plane) | none (single selected backend) |
| Mail | `toron_core::mailbox::surface::MailSurface` | toron (`mail-toron`) | none (single backend) |

Factory: `src/backend/factory.rs`. Code: `src/backend/`.

A wake's delivery route is decided once in `harness_caps::wake_route_for` — an opencode seat with a recorded `ses-*` session wakes through `harness_api` (`session.prompt`, delivery `queue`/`steer`, idempotent `msg_`), never by typing into the pane. Any API failure falls back to the plane's Inject sink; the chosen route is journaled before invoke. This is orthogonal to the pane backend below: both hc and rex seats use the same API route decision, and only the Inject fallback differs by plane.

## Identity vocabulary (ids never match across backends)

| Term | hc | rex | Notes |
|------|-------|-----|-------|
| Session id | workspace id = root terminal address (`hc:t1`) | session id (`session:…`) | Opaque; compare only within one backend |
| Session label | workspace label | session label | Human-readable; collides across sessions — never an identity |
| Pane id | terminal address (`t7`, `hc:t7`) | block id (`block:…`) | Opaque; compare only within one backend |
| Agent name | hc `toron_pin` label, else terminal name | block label | Set by spawn/rename (the trusted writer); the wake binding checks it |
| Binding stamp | `terminal.label` (`toron_pin` / `toron_project` / `toron_npub`) | none — label plus session id | Provenance `hc-label` vs `rex-label`; never mix the checks |

## Selection

**flag > env > `.env` > `stack.toml` > default**

| Var / key | Values | Default |
|-----------|--------|---------|
| `FLYWHEEL_BACKEND` / `stack.toml` `plane` | hc | rex | superlogical | auto | auto |
| `FLYWHEEL_MAIL` | toron | toron |
| `TORON_MCP_URL` / `stack.toml` `toron_url` | daemon URL | unset = in-process embed |
| `TORON_TOKEN_FILE` | the seat's own token file, set at launch; toron serve lets the caller act only as that seat | none (the operator's shell) |
| `FLYWHEEL_MAIL_NAME` / `[agent_mail] name` | identity | `flywheel` |

`stack.toml` (`toron stack init`, `toron stack show`) is the one place the address and plane live; config.toml refuses `[backend]` and `url` keys.

Ack-overdue reads (`flywheel __ack-overdue`, `Mail::ack_overdue`) are **in-process only**: they read per-recipient `message_reads` state through the mailbox projection, and the remote daemon exposes no ack-overdue tool, so the call fails loudly instead of answering an empty set. The blocked escalation's ack gate (see [loop.md](loop.md)) treats that as "not acked" and keeps its time ladder.

Mailbox root: `TORON_DATA_DIR` > `TORON_MCP_DATA_DIR` > `$XDG_DATA_HOME/toron` > `~/.local/share/toron`. Never per-pid temp. `src/mail.rs` + `src/coalition.rs` share this.

Plane selection is resolved once per process (`factory::resolve_plane`, a thin wrapper over `toron_plane::backend::plane::resolve`) and every door reads that one answer — spawn, `status`, `snapshot`, crew launch, `preflight`, captain. The table and the construction site are toron-plane's (toron ADR-0045); flywheel passes only the configured name and its `[backend] socket_path`. `REX_SESSION` records where the process runs; it is not evidence of the plane. So `auto` is rex whenever the rex CLI answers, env or no env (`bd-mknvb`), an explicit `superlogical` pin never falls back silently, and a fallback prints one line naming its reason. A door that keyed on the env instead split the planes: spawn wrote a rex session while `status` read hc (`bd-l7b05`). No door compares the CONFIGURED name to `hc`: that is the resolved plane's answer (`resolve_plane(..).serving()`), because `auto` that really serves hc must still take the hc arm and `auto` on rex must not pass `auto` as a `pane_keep` identity (`pane_keep` matches `hc`/`rex` exactly).

The fallback is per effect: reads replay on `Connect`/`Io`/`Timeout`; bounded waits on `Connect`/`Io` (a timeout is the caller's answer); **writes on `Connect` only** — a timed-out write may already have committed and there is no idempotency key. Semantic rejects and `Unsupported` surface loud, never masked. Pane ids are backend-namespaced (hc `t7`/`terminal:`, rex `block:`/`session:`), and `pane_keep` matches `"hc"` exactly, so auto skips plane-only janitor work in the safe direction. Agent status on both backends folds one OSC 7501 grammar (`toron_plane::osc7501::Board`, consumed toron-side). One-shot Lua rides `rex do -e` (`integrations/rex/session-snapshot.lua`); handler scripts would outlive the call bound and must not ride it.

Liveness on rex, strongest signal first: explicit 7501 records (interactive
pane sessions emit working/blocked/done with titles — verified live;
headless `opencode run` one-shots leave no records), then the foreground
process (`process` block method: agent binary in front is Working, a shell
is at a prompt), then `child_exited`/`process_changed` events. `pane_run` executes in the pane on both backends (text plus Enter); a headless one-shot belongs in Lua `rex.exec`, not in `pane_run`.

## Rex API contract

The adapter's wire contract lives in `../toron/crates/toron-plane/src/backend/rex_schema.rs`
(`toron_plane::backend::rex_schema`). It pins the rex API revision last
exercised (currently **11**), the methods the adapter adopts, their top-level
request/response keys, and reviewed candidates that are deliberately not
required. A method absent from the table is schema drift; `validate_response`
is called by the format/blob/target parsers before they read a field.

Adopted for the text surface:

- **`target.resolve`** — one all-session block lookup replacing the
  sessions×blocks scan. The resolver also accepts suffixes and
  case-insensitive labels, so `locate` verifies the result equals the id or
  label exactly before use; identity semantics do not widen.
- **`com.superlogical.terminal.format` + `blob_read`** — bounded reads.
  `agent_read(..., lines=0)` follows the blob to the end; a tail read seeks to
  `total - 64 KiB` and follows chunks from there, so a large scrollback is not
  fetched just to show the last lines.
- **`program_status`** — object records keep `kind`, `progress`, `app`,
  `title`, and `msg` (the old parser rebuilt a state-only sequence). The report
  that decides the Attention fold is surfaced in
  `AgentInfo.state_labels.program_status` as `{id, state, ...optional fields}`,
  so a blocked child's message travels with its `Blocked` status.

Still candidates, not wired: `data.connect` (replace the 20 ms polling in
`pane_wait_output` with a stream), `session.describe_block` (per-block
harness capabilities), and `session.attach_all` (one attach before a data
connection).

Update ritual when rex adds an API: `rex api describe <method>` → add or
promote a row in `rex_schema.rs` → add the typed request builder/parser and a
fixture test → add the method to `REQUIRED_API_GROUPS` only once it is
adopted → run `mbx test -p toron-plane` and the opt-in
`live_rex_format_blob_and_target_resolve_round_trip` probe. Keep
`TESTED_API_REVISION` honest; it is evidence, not a compatibility promise.

Manual rex crews (the escape hatch for a harness with no spawn recipe): `rex new` a session, `split` blocks, `block rename` each to its pin, start the harness via the block itself, and record `pane_id`/`name`/`harness` rows in the project's `.flywheel/agent-names.json` mirror (recover/rebind read it when the registry is empty). Bindings verify through the rex label (label plus session) with provenance `rex-label`; stamped-token panes keep the token path on every backend. Inbox observe on rex reads classified `agent_list` rows projected onto the pane shape; `pane_list` leaves status Unknown by construction and would silence every ring.

```bash
flywheel backend list --json
flywheel backend status
flywheel backend schema
toron stack init --plane <auto|rex|superlogical|hc>
```

`backend schema` prints the rex contract from `toron_plane::backend::rex_schema`
as JSON: tested revision, adopted and candidate methods, and their top-level
request/response keys. Diff it after a server upgrade before promoting a
candidate; it is a view of the single source, not a second hand-maintained
list.

hc OpenRPC. Socket: `HC_SOCKET_PATH` or `$XDG_STATE_HOME/herdr-core/$HC_SESSION/$HC_SESSION.sock`.

## Backend conformance

`toron_plane::backend::conformance` runs one generic contract over every
`Backend` impl. All trait methods answer a typed result: `Ok`, `Err(Unsupported)`
(a capability the backend deliberately lacks), or `Err(other)` (a real failure).
`agent_alive` is `Result<Option<bool>, BackendError>`: `Ok(Some)` = alive/dead,
`Ok(None)` = unknown/inconclusive, `Err(Unsupported)` = no probe at all.

Each impl declares a manifest of expected `Unsupported` methods. The suite
fails both when a declared method answers something other than `Unsupported`
and when an undeclared method answers `Unsupported`, so a silently-unimplemented
method cannot pass. It runs unconditionally over the in-memory `MockBackend`;
`#[ignore]`d, env-gated live runners cover the read-only surface of hc (`HC_BIN`)
and rex (`REX_BIN_DIR`). `probe_agent_liveness` skips `Unsupported` quietly —
only `Ok(None)` is an inconclusive probe.

## Effect-kernel authority

Runtime adapters are the effect boundary. Resolve host identity, paths, configuration, clocks, process paths, and network clients once, then pass them into interpreters. Reducers never read these sources directly. A daemon or remote backend returning no proof yields `unknown` or a loud degraded result, never an invented success. See [effect-kernel discipline](effect-kernel.md).

## Runtime

- Durable engine: in-house (local sqlite store, no server; toron ADR-0043, indexed at [toron decisions](../../toron/docs/decisions/README.md))
- Toron daemon (optional): `toron daemon` / `com.toron.serve`, `127.0.0.1:18080`. Passphrase file, never plist.
- State: `~/.local/state/flywheel/` — event logs, per-project `loops/<project>.json` (`src/state.rs`)
- Config: `~/.config/flywheel/config.toml` — models registry `models.toml` uses composite `provider/model` keys (e.g. `[models."opencode-go/deepseek-v4.1-flash"]`); `Profile.provider` pins the composite; bare `--model`/`--provider` on spawn is lenient fallback, profile routing is strict.

Copy `.env.example` → `.env`. Never commit tokens.
