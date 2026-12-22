# Migrating to 0.28.0: hostname ownership

`[ingress].hostname` accepts a list since 0.28.0. Files with a single string
work unchanged, but the agent is now stricter about who may use a name.

**Update both sides before writing a list**, explicit or built from `[vars]`. A
CLI older than 0.28.0 cannot parse it, and a 0.28.0 CLI refuses to send it to an older agent.

**A name in use outside rpi stops its first deploy.** Before 0.28.0 the first
deploy replaced a hand-written cloudflared rule or DNS record for the same
name. Now it fails before the build and shows what occupies the name:

- a rule in cloudflared's `config.yml` that points at another service: delete
  the rule, restart cloudflared, then deploy;
- a DNS record that does not point at the agent's tunnel: delete the record in
  Cloudflare, then deploy.

A record that already points at the agent's tunnel is adopted. Names that rpi
already routes are not affected.

**A name belongs to one project or environment.** If two of them declared the
same hostname before the update, the most recently deployed one keeps it, and
the other gets a 409 on its next deploy naming the holder. Give it another
name, or remove the hostname from the holder and deploy that first.
