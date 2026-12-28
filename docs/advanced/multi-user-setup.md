# AIDA Multi-User Setup Guide

**Last updated**: 2026-12-28

A team shares one AIDA requirement store through git. A plain `aida init` gives you a shared multi-user requirement store: the orphan `aida-store` branch on your remote, with a local read cache per clone. It already gives you offline capability and git-native conflict resolution, with no server to run and no database to administer. [Storage modes](storage-modes.md) describes it and its variant in a sibling repository.

## PostgreSQL (removed)

Earlier releases could keep the store in a PostgreSQL database. That support was removed after v0.17.0:

- any command given a `postgres://` or `postgresql://` address with `--file` stops with an error that names v0.17.0;
- `aida db migrate --from postgres` and `--to postgres` do the same.

If data is still in a PostgreSQL database, export it once with v0.17.0, the last release with the support, through a project registry entry; giving v0.17.0 the address with `--file` does not work. [Storage modes: PostgreSQL (removed)](storage-modes.md#postgresql-removed) has the commands and how to check that every spec arrived. AIDA does not touch existing PostgreSQL servers, containers or volumes; remove them yourself once the data is exported.
