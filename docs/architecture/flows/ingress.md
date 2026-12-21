# Cloudflare Tunnel ingress

When a project declares public hostnames, `rpi` publishes them to the internet
through a Cloudflare Tunnel instead of opening any port on the Pi itself.
This document covers the one-time setup that creates or adopts that tunnel,
what happens on every deploy that keeps the hostnames routed to the right
place, what happens when `rpi rm` removes those routes again, and the path a
real request takes to reach the container. See `flows/agent-setup.md` for the
rest of the one-time bootstrap (installing the binary, the systemd unit) and
`flows/deploy.md` for the full deploy pipeline this fits into.

```mermaid
sequenceDiagram
    participant Setup as Setup command (one-time)
    participant CF as Cloudflare API
    participant CFD as cloudflared config (on Pi)
    participant Dep as Deploy route stage
    participant Rm as rpi rm (ingress remove)

    Note over Setup: sudo rpi agent setup --with-cloudflared (token file + domain)
    alt config.yml already present (hand-built tunnel)
        alt config's tunnel: field already looks like a tunnel id
            Note over Setup,CFD: adopt in place — id read straight from config.yml, no Cloudflare API call; the file is never rewritten and cloudflared is never restarted for this
        else tunnel: field is a name, not an id
            Setup->>CF: resolve tunnel id by name (find or create)
            CF-->>Setup: resolved tunnel id
            Note over Setup,CFD: config.yml is still never rewritten and cloudflared still never restarted; only the resolved id is recorded (in agent.toml)
        end
    else no config.yml yet
        Setup->>CF: find or create tunnel (by name)
        alt tunnel already exists on Cloudflare
            CF-->>Setup: existing tunnel id (secret not recoverable)
        else no tunnel with that name
            CF-->>Setup: new tunnel id + secret
        end
        Setup->>CFD: write credentials file (fresh tunnels only) + config.yml, enable cloudflared service
    end

    Note over Dep: later, every deploy whose rpi.toml declares hostnames, or whose project still holds dropped ones
    Dep->>CFD: before fetch — is any never-routed name in another rule?
    Dep->>CF: before fetch — is any never-routed name in another DNS record?
    Note over Dep,CF: a foreign rule or record fails the deploy before anything is built
    Dep->>CFD: route stage — read config.yml
    alt every name already routed to this exact service, none dropped
        Note over Dep,CFD: no change — DNS and cloudflared left untouched
    else names are new, dropped, or point at a different service
        Dep->>CFD: set and drop all rules in one write, keep catch-all last
        Dep->>CF: upsert proxied DNS CNAME for each new or changed name
        Dep->>CFD: restart cloudflared once
        alt DNS update or restart fails
            Dep->>CFD: roll back config.yml to its prior contents
        end
        Dep->>CF: delete the DNS CNAME of each dropped name (failure is a warning)
    end

    Note over Rm: later, `rpi rm <project>` (project holds hostnames)
    Rm->>CFD: read config.yml
    alt matching ingress rules found
        Rm->>CFD: drop them all, restart cloudflared once
    else no matching rule (already caught up, or never routed)
        Note over CFD,Rm: config.yml left untouched
    end
    Rm->>CF: delete each name's DNS CNAME if it points at this tunnel
```

```mermaid
flowchart LR
    user["End user"] -->|HTTPS| edge["Cloudflare edge (proxied DNS)"]
    edge -->|"outbound tunnel connection"| cfd["cloudflared (on Pi)"]

    subgraph pi["Raspberry Pi"]
        cfd --> port["Stable host port (127.0.0.1)"]
        port --> container["Project's container"]
    end
```

## Walkthrough

1. **Two different kinds of adoption, both about avoiding downtime.** The
   one-time setup command (`rpi agent setup --with-cloudflared`, detailed in
   `flows/agent-setup.md`) first checks whether a `cloudflared` config file
   already exists on disk. If it does — a tunnel someone built by hand — that
   file's contents are adopted exactly as-is: the file itself is never
   rewritten, and `cloudflared` is never restarted or newly enabled as part
   of adopting it. Whether adoption also has to talk to the Cloudflare API
   depends on the shape of the file's `tunnel:` field. When it already looks
   like a tunnel id (the 36-character hyphenated hex string `cloudflared`
   itself writes there), the id is read straight out of the file and setup
   makes no API call at all. When it's a human-chosen name instead, setup
   can't just read an id off disk — it has to resolve that name to a real
   tunnel id via the Cloudflare API (the same lookup described in the next
   step), and it's that resolved id, not anything from the file, that ends
   up recorded in `agent.toml`. Either way the config file on disk stays
   untouched.
2. **Finding or creating the tunnel resource itself.** This same Cloudflare
   API call — ask for a tunnel with the target name — covers both the
   name-resolution case just described and the case where no `config.yml`
   exists yet at all. If a tunnel by that name already exists there (created
   outside `rpi`, or left over from an earlier attempt, or the one an
   operator hand-built), its id is reused — but its secret can never be
   recovered from the API, so an adopted tunnel must already have its own
   credentials file sitting on disk, or setup reports an error rather than
   guessing. If no tunnel exists under that name, a brand-new one is created
   together with a freshly generated secret, which setup writes to a
   credentials file it fully owns. Only in this fresh-install case (no
   `config.yml` on disk yet) does setup go on to write `config.yml` and
   enable `cloudflared` as a background service; when adopting an existing
   file — whether or not resolving its tunnel name took an API round trip —
   the file stays exactly as it was and the service is never (re)enabled.
3. **From here on, every deploy that declares hostnames repeats a much
   smaller cycle.** `rpi.toml`'s `[ingress].hostname` holds one name or a
   list (see the `rpi-toml` skill for the field); all of them route to the
   same service, and the first is the primary one. The registry records which
   deploy key holds each name — a *claim* — from the start of the first deploy
   that declares it until its route is gone. A name another project or
   environment holds is refused, naming the holder: once when the request
   arrives, and again atomically when the deploy starts, so two concurrent
   deploys cannot both win. The route stage reads the current `config.yml`
   and only touches the entries of this key's own names, leaving every other
   rule (and the catch-all, which always stays last) untouched.
4. **The route stage is idempotent by design.** If every name is already
   pointed at the exact service this deploy would set, and nothing was
   dropped, nothing is written, no DNS call is made, and `cloudflared` is not
   restarted — the stage still reports success either way, so a `route: ok`
   in the CLI's pipeline view doesn't by itself tell you whether anything
   actually changed. The one exception is a name whose claim was never
   confirmed as routed: its DNS record and the restart are redone even when
   the rule is already there, which repairs an agent killed half way.
5. **When routes do change,** the new `config.yml` is written first, with all
   added, changed and dropped names in one edit. Then the Cloudflare API is
   asked to point a proxied CNAME for each new or changed name at the tunnel
   (updating this tunnel's own record in place if one exists or creating it
   otherwise), and finally `cloudflared` is restarted — once, however many
   names changed. Because the agent runs as a background service, restarting
   a per-user `cloudflared` unit needs a couple of environment variables
   (`XDG_RUNTIME_DIR`, `DBUS_SESSION_BUS_ADDRESS`) that the restart command
   supplies itself whenever they aren't already present. Edits by deploys of
   different projects take turns, and a route stage that has started runs to
   completion even if the deploy is cancelled meanwhile; the project's next
   deploy waits for it. **Dropped names** are
   the claims that are no longer declared. Because claims outlive a failed
   deploy, a name dropped in a deploy that broke during the build is still
   cleaned up by the next one. Their DNS records are deleted last; if that
   fails, the deploy succeeds with a warning, the claim stays, `rpi doctor`
   lists it, and the next deploy tries again.
6. **Any failure between the config write and the restart rolls the file
   back.** `config.yml` is restored to exactly what it held before this deploy
   touched it. This is deliberate: leaving the edited file in place would make
   the *next* deploy's "is this already routed?" check say yes, and it would
   never retry the DNS/restart step again. A DNS record that already got
   written before the failure, though, is not undone by this rollback.
7. **Removing a project** (`rpi rm`, `rpi env destroy`, or the TTL reaper)
   undoes both sides of every route the key holds, including names left over
   from an earlier list. Matching rules are dropped from `config.yml` in one
   edit with one `cloudflared` restart; if there are none, the file is left
   untouched and `cloudflared` is not restarted. Either way, the DNS records
   are deleted next, each only if it points at this tunnel — an
   already-absent record is not an error, and somebody else's record is left
   in place with a log line. A name this key never routed, which a
   hand-written rule sends elsewhere, keeps both its rule and its record. If
   Cloudflare isn't configured (the disabled
   ingress backend), nothing is touched and the CLI's note tells the operator
   to delete the records manually instead. If the restart fails, `config.yml`
   is rolled back the same way a failed route change is (step 6), and the
   whole remove fails before any DNS delete runs, leaving everything in place
   for a later retry.
8. **The stable host port is why `config.yml` rarely needs to change at
   all.** Each project keeps the same host port across every redeploy
   (allocated once, kept stable elsewhere in the pipeline — see
   `flows/deploy.md`), and rpi's own Compose override binds that port to
   `127.0.0.1` by default and pins `restart: unless-stopped` on the public
   service so it survives a host reboot without manual intervention. Because
   the port doesn't change, the `cloudflared` ingress rule doesn't either —
   only a hostname's first deploy, or an explicit change to it, ever
   rewrites `config.yml`. This is also why a project's own Compose file must
   not publish a fixed host port for the same service: doing so fights with
   the port rpi's override is trying to bind, instead of just exposing the
   container port and letting the override supply the host side.
9. **Failure — Cloudflare isn't configured (missing or unreadable token).**
   When Cloudflare ingress isn't set up, or its token file can't be read,
   the agent uses a disabled ingress backend for every deploy until that's
   fixed. A deploy that declares a hostname still completes successfully:
   the route stage is marked **skipped**, not failed, `config.yml` is never
   touched, and a line tells the operator to route the hostname manually
   (with the exact command to enable automatic ingress instead).
10. **Failure — a hostname is already in use outside rpi.** For every name
    this key has never routed, the agent looks before it fetches or builds
    anything. A `config.yml` rule that sends the name to a different service,
    an A, AAAA or CNAME record that does not point at this tunnel, or a name
    outside the agent's zone fails the deploy with a message showing what
    occupies the name, and the running version is not touched. A record that
    already points at this tunnel is adopted; a hand-written rule to another
    local service has to be deleted by the operator first. The DNS check is
    repeated right before the write. For a name this key has routed before,
    a CNAME to a *different* Cloudflare tunnel may be rewritten — that is what
    a recreated tunnel leaves behind — but any other record is never
    overwritten.
11. **Failure — `cloudflared` isn't running (or won't restart).** If the
    configured restart command fails — for instance the systemd `--user`
    unit was never installed, or is broken — the route stage fails and
    `config.yml` is rolled back to its prior contents so the next deploy
    retries the same edit. Any DNS write that already succeeded before the
    restart attempt is left in place, so the public DNS record can briefly
    point at a route `cloudflared` itself doesn't know about yet, until a
    later deploy manages to restart it successfully.

## Source anchors

- `crates/bin/src/agent/setup.rs` — the one-time setup command's adoption
  logic: reads an existing `cloudflared` config.yml, decides whether its
  `tunnel:` field already looks like a tunnel id (`looks_like_tunnel_id`) or
  needs resolving by name via the Cloudflare API, and records whichever id
  results into `agent.toml` without ever rewriting the adopted config.yml or
  enabling the `cloudflared` service.
- `crates/infrastructure/src/cloudflare.rs` — the Cloudflare API client:
  resolves the account from the token, finds-or-creates (adopts) a tunnel by
  name, looks up the address record occupying a name, upserts the proxied
  DNS CNAME that points a hostname at the tunnel, and deletes that CNAME.
  Both writes refuse a record that belongs to somebody else; an absent record
  is not an error.
- `crates/infrastructure/src/cloudflared.rs` — edits the local `cloudflared`
  `config.yml` (sets and drops all of a key's rules in one edit, keeps the
  catch-all last), checks never-routed names against foreign rules and
  records, calls the Cloudflare API for DNS, restarts `cloudflared` at most
  once, and rolls the file back on any DNS/restart failure; also the
  disabled-ingress fallback used whenever Cloudflare isn't configured.
- `crates/infrastructure/src/repo.rs` — the hostname claims: who holds which
  name and whether it was ever routed, enforced in the same transaction that
  registers a deploy.
- `crates/application/src/deploy.rs` — derives never-routed and dropped names
  from the claims, runs the check before fetch, and records the outcome of the
  route stage.
- `crates/application/src/remove.rs` — removes the routes of every claim a key
  holds.
- `crates/domain/src/hostname.rs` — hostname validation shared by the CLI and
  the agent.
- `crates/infrastructure/src/hostnet.rs` — best-effort local network address
  detection, used only for the LAN-exposure log line; it does not
  participate in the Cloudflare Tunnel path and does not allocate the stable
  host port (that's `repo.rs`, covered in `flows/deploy.md`).
- `crates/infrastructure/src/overrides.rs` — writes rpi's Compose override
  that maps the allocated host port to the container's port, binds it to
  loopback by default, and pins the `restart: unless-stopped` policy the
  public service needs to survive a reboot.
