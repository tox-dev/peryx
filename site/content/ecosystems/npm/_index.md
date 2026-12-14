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

Open an index and choose a package to see its releases. The page opens at `latest`. If the publisher has only used
prerelease tags, it opens at the highest version. Choose a version to copy its install command, read its README, check
dependencies or download its tarball. The download uses the same index route. Configure that route in `.npmrc` before
running the install command.

The source badge identifies the hosted or cached index. **Metadata only** means this node has seen the release but has
yet to fetch its tarball. **Local** means the node recorded the download or publish. If the stored tarball exceeds the
route’s size limit, the page shows **Blocked by size policy** and hides the download link and install command. Check the
exact version you need before [taking a worker offline](@/ecosystems/npm/guides/ci-cache.md).

<figure class="screen">
  <img class="screen-light" src="/screens/npm-package-light.png"
       alt="A hosted npm package with a pinned install command, integrity digest and release tags" loading="lazy">
  <img class="screen-dark" src="/screens/npm-package-dark.png"
       alt="A hosted npm package with a pinned install command, integrity digest and release tags" loading="lazy">
  <figcaption>Select a version to inspect what a lockfile will install, even after a tag moves.</figcaption>
</figure>

The package list and `npm search` use local records. Search requires a resolvable `latest` tag. Use the package list to
find a release published only under `beta`. For a virtual index with a restricted layer, use `npm search` so peryx can
check the caller's access on every layer.

## Operational checks

- [Warm a CI cache](@/ecosystems/npm/guides/ci-cache.md) and repeat the build offline.
- [Manage releases](@/ecosystems/npm/guides/publish.md) without breaking pinned installs.
- [Choose an advisory source](@/ecosystems/npm/reference/settings.md) before enabling `npm audit`.
- [Check a distributed publish](@/ecosystems/npm/reference/availability.md) after a timeout.

## Comparing registries

The [registry comparison](@/ecosystems/npm/registry-comparison.md) covers package resolution, tags and offline installs.
The [npm benchmarks](@/ecosystems/npm/performance.md) compare Peryx and Verdaccio on install time, throughput and
latency.
