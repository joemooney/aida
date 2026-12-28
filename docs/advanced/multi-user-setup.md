# AIDA Multi-User Setup Guide

**Last updated**: 2026-12-28

A team shares one AIDA requirement store through git. A plain `aida init` gives you a shared multi-user requirement store: the orphan `aida-store` branch on your remote, with a local read cache per clone. It already gives you offline capability and git-native conflict resolution, with no server to run and no database to administer. [Storage modes](storage-modes.md) describes it and its variant in a sibling repository.

## PostgreSQL (removed)

Earlier releases could keep the store in a PostgreSQL database (`aida --file postgres://…`). That support was removed after v0.17.0:

- any command given a `postgres://` or `postgresql://` address with `--file` stops with an error that names v0.17.0;
- `aida db migrate --from postgres` and `--to postgres` do the same.

If data is still in a PostgreSQL database, export it with v0.17.0, the last release with the support:

```bash
# with the v0.17.0 binary
aida --file "<postgres-address>" db export-git -o aida-store   # to a git-backed store directory
# or to a single file
aida --file "<postgres-address>" db migrate --from postgres --to yaml --output requirements.yaml
```

Then use the exported store or file with the current release. AIDA does not touch existing PostgreSQL servers, containers or volumes; remove them yourself once the data is exported.
