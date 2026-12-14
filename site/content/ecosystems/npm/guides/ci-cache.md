+++
title = "Cache dependencies for CI"
description = "Warm the exact versions in a lockfile and test a build without upstream access."
weight = 1
+++

Use the same registry URL when you generate the lockfile and when you run CI. A loopback address works for the
[local tutorial](@/ecosystems/npm/tutorials/getting-started.md). For shared workers, use a hostname they can all reach.

## Warm the cache

From the project directory, check the registry and install with a new client cache. Choose an unused directory for each
check. Run `npm ci` in a disposable checkout because it replaces `node_modules`.

```shell
npm config get registry
npm ci --cache ./warm-check --ignore-scripts --no-audit
```

A metadata request alone leaves the tarballs upstream. Repeat the install on each target platform if optional
dependencies differ. In a replicated deployment, [warm each serving node](@/ecosystems/npm/reference/availability.md).

## Repeat with peryx offline

Stop the tutorial server and restart it from the same directory. Keep the original data directory and configuration.

```shell
peryx serve -c peryx.toml --data-dir ./peryx-data --offline
```

Wait for the listener to start. In the consuming project, run the following commands.

```shell
npm ping
npm ci --cache ./offline-check --ignore-scripts --no-audit
```

Leave npm itself online so it can reach peryx. Check the server log for a successful `GET` of the locked `.tgz`. An
existing npm cache can hide a missing tarball. A direct URL or Git dependency can bypass peryx, so block external
network access on the worker when testing an air-gapped build.

These commands skip lifecycle scripts and vulnerability checks. Test any build scripts that download additional files
separately, and plan how to [check advisories](@/ecosystems/npm/reference/settings.md) before disconnecting.
