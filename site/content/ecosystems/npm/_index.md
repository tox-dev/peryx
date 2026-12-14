+++
title = "npm"
description = "How npm packages map to cached, hosted and virtual indexes, registry routes and client configuration."
weight = 3
sort_by = "weight"
template = "section.html"
[extra]
logos = [ "logos/npm.svg"]
+++

The [npm CLI](https://docs.npmjs.com/cli/) asks a registry for a **package** by name, including its **scope** if it has
one. For `@team/widgets`, the scope is `@team`. The registry returns a JSON document called a **packument**. It lists
versions, their dependencies and the **distribution tags** that point to versions. The client chooses a version and
downloads its **tarball** (`.tgz`).

## Activation and ownership

Set `ecosystem = "npm"` on each npm index. Without an npm index, peryx installs no npm routes. The shared
[index model](@/core/repositories/indexes.md) controls which indexes clients can reach. Each npm registry URL includes
its route, for example `https://packages.example.org/npm/`.

See [ecosystem boundaries](@/contributing/ecosystem-boundaries.md) for the division of work between the npm driver and
shared crates.

## npm index roles

- A **cached** index fetches metadata on demand. A request for a tarball fills the cache for that version.
  [Cache a dependency](@/ecosystems/npm/tutorials/getting-started.md) and check where npm downloads it.
- A **hosted** index stores your releases. A version identifies one tarball. A tag such as `beta` can move to another
  version. [Publish a scoped package](@/ecosystems/npm/tutorials/team-registry.md) and install it in a second project.
- A **virtual** index combines hosted and cached indexes under one URL. A hosted match takes precedence for the whole
  package. The [fallback policy](@/ecosystems/npm/reference/policy.md) also lets you reserve names before the first
  publish.

## Protocol and clients

Configure `registry` in `.npmrc` and scope the credential to the same host and path. The registry rewrites tarball URLs
to the route the client used. See [HTTP endpoints](@/ecosystems/npm/reference/endpoints.md) for requests and
[standards](@/ecosystems/npm/reference/standards.md) for compatibility limits.

## Web UI and search

Open an index to browse package names, latest versions and descriptions. A package link opens its metadata. The list and
`npm search` use hosted records and cached metadata with a `latest` tag. Neither queries a remote catalog. For a virtual
index with a restricted layer, use `npm search` so peryx can check the caller's access on every layer.

## Operational checks

- [Warm a CI cache](@/ecosystems/npm/guides/ci-cache.md) and repeat the build offline.
- [Manage releases](@/ecosystems/npm/guides/publish.md) without breaking pinned installs.
- [Choose an advisory source](@/ecosystems/npm/reference/settings.md) before enabling `npm audit`.
- [Check a distributed publish](@/ecosystems/npm/reference/availability.md) after a timeout.

## Comparing registries

The [registry comparison](@/ecosystems/npm/registry-comparison.md) covers package resolution, tags and offline installs.
The [npm benchmarks](@/ecosystems/npm/performance.md) compare Peryx and Verdaccio on install time, throughput and
latency.
