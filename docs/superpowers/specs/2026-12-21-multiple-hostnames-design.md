# Multiple public hostnames per project — Design

Date: 2026-12-21
Status: draft, awaiting owner approval
Extends: `2026-07-24-environment-overlays-design.md` (hostname-hijack check),
`2026-07-12-compat-versioning-design.md` (feature handshake).

## Goal

One project, and each of its environment overlays, can answer on several public
hostnames. All of them route to the same `[ingress]` service and port. rpi
creates and removes the cloudflared rule and the DNS record of every name, and
never takes a name that somebody else uses.

First consumer: myboard, whose widget apps move to their own subdomains
(`board.iiskelo.com` plus `board-medications.iiskelo.com`, and so on per
environment). One Compose stack serves them all and picks the app by `Host`.

## Today

Read at `6c12def`:

- `[ingress].hostname`, `ProjectConfig.hostname`, `ProjectDto.hostname` and the
  `projects.hostname` column each hold one optional name.
- The route stage upserts that name. Changing it leaves the old cloudflared
  rule and DNS record behind: the registry row is overwritten at the start of
  the deploy, so nothing remembers the old name.
- `rpi rm` and `rpi env destroy` remove only the name currently registered.
- The only collision check compares an environment with its base project. Two
  unrelated projects can declare the same name, and the last deploy wins.
- `put_tunnel_cname` overwrites any existing CNAME, and `delete_tunnel_cname`
  deletes any CNAME, without checking where it points.
- The HTTP healthcheck requests `http://127.0.0.1:<host_port><path>`. It does
  not use the hostname at all.

## Why not a wildcard

Checked against Cloudflare's documentation and source on 2026-12-21:

- cloudflared accepts `*` only as the first character of a rule's hostname
  (`*.example.com`). `validateHostname` in `ingress/ingress.go` rejects
  `board-*.example.com` with `errBadWildcard`.
- `*.iiskelo.com` would capture every other site in the zone.
- Universal SSL on a full-setup zone covers the apex and first-level names
  only, so the names must stay flat.

Sources:
[configuration file](https://developers.cloudflare.com/cloudflare-one/networks/connectors/cloudflare-tunnel/do-more-with-tunnels/local-management/configuration-file/),
[ingress.go](https://github.com/cloudflare/cloudflared/blob/master/ingress/ingress.go),
[Universal SSL limitations](https://developers.cloudflare.com/ssl/edge-certificates/universal-ssl/limitations/).

A wildcard in the list is a validation error.

## Configuration

`[ingress].hostname` accepts a string or a list of strings:

```toml
[ingress]
service = "client"
port = 80
hostname = ["board.iiskelo.com", "board-medications.iiskelo.com"]
```

- The **first** name is the primary one.
- `hostname = "x"` means exactly what it means today and equals `["x"]`.
- In an overlay the value replaces the base value as a whole, like every other
  array. `""` or `[]` clears it.
- Each entry goes through the existing DNS-name validation after `${...}`
  substitution. Names are lower-cased. An empty entry or a duplicate is an
  error.

### Alternatives rejected

- **`hostname` plus a second key (`aliases`, `hostnames`).** The base-file
  parser of released CLIs ignores unknown keys. An old CLI would deploy the
  primary name alone, and the new agent would then see the other names as
  dropped and delete their routes. With a list under the existing key, an old
  CLI stops with a type error before it contacts the agent. A second key also
  has to be overridden separately in every overlay.
- **A table per name with its own service and port.** Nothing needs it. The
  union type leaves room to add it later.

## Primary hostname

The primary name is used for `RPI_HOSTNAME`, the URL in the deploy stamp and the
legacy single-name fields on the wire. There is no new runtime variable.

The HTTP healthcheck still connects to the host port on loopback. What changes is
the `Host` header:

- With **several** names declared, the probe sends `Host: <primary>`. The
  application picks its content by `Host`, so the probe has to say which site it
  checks. myboard's draft answers `421` to an unknown host, so today's
  `Host: 127.0.0.1:<port>` would fail every deploy.
- With one name or none, the probe is exactly what it is today. Sending the
  hostname there could change the result for existing projects, for example ones
  that redirect their public host to HTTPS.

Docker healthchecks and the TCP probe are unaffected.

## Registry

`projects.hostname` keeps the primary name. Two additions, in one migration:

- `projects.hostnames`: a JSON list of all declared names, primary first.
- A table of claims:

```sql
CREATE TABLE hostname_claims (
    hostname TEXT PRIMARY KEY,
    project  TEXT NOT NULL,
    routed   INTEGER NOT NULL DEFAULT 0
);
```

A claim means "this deploy key holds this name". It is created when a deploy
starts and released when the route is gone. `routed = 1` means the agent has
applied the route at least once. The table does two jobs:

- **Exclusivity.** `ProjectRepository::upsert` claims every declared name in the
  same transaction that writes the row. If another key holds one, the whole
  upsert fails with a conflict. Concurrent deploys cannot both win.
- **Memory.** Claims that are no longer declared are the names to clean up. They
  survive a deploy that fails halfway, so the next one still removes them.

The migration creates a `routed = 1` claim for each existing project hostname.
If two rows already share a name, the most recently deployed one gets the claim.
The other project keeps running and gets the conflict error on its next deploy.

## Ownership rules

| Check | Where | Result |
| --- | --- | --- |
| Overlay shares any name with the base file | CLI, while resolving | error naming the shared names |
| Environment shares any name with its registered base | agent, before queueing | 409 |
| Name is claimed by any other project or environment | agent, before queueing, then again in the upsert transaction | 409 naming the holder |
| `config.yml` routes the name to another service | agent, before fetch | deploy fails, shows that service |
| An A, AAAA or CNAME record exists and does not point at this tunnel | agent, before fetch, and again right before the write | deploy fails, shows the record type and target |
| Name is outside the agent's configured zone | agent, before fetch | deploy fails |

The three "before fetch" checks run only for names that are not `routed` yet.
They stop the deploy before anything is built or restarted, and established
projects make no extra API calls.

Consequences:

- **Adopting a hand-made route.** A DNS record that already points at this
  tunnel is accepted. A `config.yml` rule that sends the name to a different
  local service is not. Today the first deploy silently replaces such a rule.
  The error tells the operator to delete it first.
- **Recreated tunnel.** For a `routed` name, a CNAME that points at another
  `*.cfargotunnel.com` may be rewritten. Otherwise recreating the tunnel would
  leave every project stuck. Any other record is never overwritten.
- **Moving a name between projects.** Deploy the old holder without the name, or
  remove it, and then deploy the new one.

With ingress disabled on the agent, only the registry checks apply.

## Deploy

The `Ingress` port changes from one name at a time to the whole set:

```rust
async fn check(&self, new: &[String], host_port: u16) -> Result<(), DomainError>;
async fn sync(&self, plan: &RoutePlan, log: Arc<dyn LogSink>) -> Result<SyncReport, DomainError>;
async fn remove(&self, claims: &[HostnameClaim], log: Arc<dyn LogSink>) -> Result<(), DomainError>;
```

`check` runs right after the registry upsert. `sync` is the route stage, and it
also runs when the list is empty but old claims remain:

1. Read `config.yml` once. Set the rule of every declared name, drop the rule of
   every name to be removed, keep the catch-all last.
2. If nothing changed and every name is `routed`, stop. There is no API call and
   no restart, as today.
3. Write the file, ensure DNS for the new or changed names, and restart
   cloudflared **once**, whatever the number of names.
4. If a step fails, restore the file and fail the deploy, as today. The names
   stay unrouted, so the next deploy retries them.
5. Delete the DNS records of the removed names, then release their claims.

If step 5 fails, the deploy still succeeds, with a warning. The new version is
live and the old name already returns 404. The claim stays, so the next deploy
retries and doctor reports it.

A DNS record is deleted only if it points at this tunnel. Otherwise it is left
in place with a log line. A `config.yml` rule is dropped if the claim is
`routed` or the rule points at this project's port.

Two existing hazards grow with several names and are fixed here:

- `config.yml` edits from different projects can interleave. A mutex in the
  adapter serializes them.
- Cancelling a deploy during the route stage can leave the file edited but
  cloudflared not restarted. Once started, `sync` runs to completion.

With ingress disabled, the route stage is skipped with today's warning, listing
all names. Removed names are released if they were never routed, and otherwise
kept for when ingress is enabled again.

## Removal

`rpi rm`, `rpi env destroy` and the TTL reaper share `RemoveProject`. It removes
the routes of every claim the key holds, including names left from an earlier
list, with one restart, and then deletes the claims with the row. As today, a
failure aborts the removal so it can be retried, and removing a base project
does not remove its environments.

## Output

- `rpi config show` prints the merged `hostname` in the form it was written. The
  `[runtime]` block shows the primary name.
- `rpi ls` shows `board.iiskelo.com (+1)`.
- `rpi rm` lists every removed name.
- `rpi doctor` applies its two ingress checks to every declared name. A new
  check reports dropped names whose cleanup is still pending.
- `rpi init` still asks for one hostname.

## Compatibility

`ProjectDto` keeps `hostname` (the primary name) and gains an optional
`hostnames`. The list and remove responses gain `hostnames` the same way.

| CLI | Agent | Behaviour |
| --- | --- | --- |
| new | new | full list |
| new | old, one name | works as today; the list is not needed |
| new | old, several names | the CLI refuses before deploying and asks to update the agent (`multi-hostname` feature, policy Required) |
| old | new, `hostname = "x"` | `hostnames` is absent, so the agent uses `[hostname]` |
| old | new, `hostname = [...]` | the old CLI cannot parse the file and stops |

An absent `hostnames` is a true statement that there is at most one name, since
an old CLI cannot read a list. The agent can therefore clean up safely after it.

The agent repeats the name validation, because it cannot trust the client. The
rule moves to `pi-domain` so that both sides share it.

Release: a minor version, expected to be 0.28.0, for both the CLI and the agent.
Rolling the agent back past the migration needs a database backup, as with
earlier migrations.

## Testing

- Parsing: string, list, empty, duplicates, wildcard, upper case, substitution
  inside a list, overlay replace and clear.
- Overlay overlap on a primary and on a secondary name, in the CLI and the agent.
- Registry: migration with and without duplicate names, claim conflict rolls the
  row back, claims survive a failed deploy.
- Adapter, against a mock API: several names with one restart, no-op, dropped
  name, rollback, foreign CNAME and A records, foreign rule, own record adopted,
  retarget only for routed names, two concurrent syncs.
- HTTP client, against a local stub server: record lookup and guarded delete.
- Deploy and remove use cases: check runs before fetch, a failed build keeps old
  names, every claim is removed, cleanup failure is a warning.
- Healthcheck: `Host` is the primary name with several names, unchanged with one.
- Wire compatibility in both directions, and the feature gate.
- End to end: extend `env-negative` with a secondary-name overlap and
  `runtime-vars` with a list. The e2e agent has no Cloudflare, so real DNS is
  covered only by the first deploy on the Pi.

Docs to update: `docs/architecture/flows/{ingress,deploy,environments,observability}.md`,
`storage.md`, the README, and the `rpi-toml` and `rpi-cli` skills.

## Non-goals

- Wildcards, names in more than one zone, a separate service or port per name.
- Moving a name between projects in one step.
- `RPI_HOSTNAMES` or any other new runtime variable.
