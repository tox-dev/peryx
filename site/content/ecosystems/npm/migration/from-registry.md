+++
title = "Switch an npm registry"
description = "Preserve private names, release channels and locked installs during cutover."
weight = 1
+++

## Inventory the old registry

List hosted package names, all versions still in use and the targets of `latest` and prerelease tags. Keep the original
tarballs and integrity values. Check the [registry comparison](@/ecosystems/npm/registry-comparison.md) for differences
in fallback and upstream behavior.

## Test one package

Configure a [team registry](@/ecosystems/npm/tutorials/team-registry.md) and protect private scopes before clients can
reach the new route. In a disposable project, compare the same release on both registries.

```shell
npm view @team/widgets@1.0.0 dist.integrity --registry=https://old.example.org/npm/
npm view @team/widgets@1.0.0 dist.integrity --registry=https://packages.example.org/npm/
npm dist-tag ls @team/widgets --registry=https://packages.example.org/npm/
```

Check scope overrides before comparing results. If the digests differ, stop and find the original tarball. Rebuilding
from the same source can change the archive bytes.

## Switch clients

Update project and CI registry settings, including credential paths. Review the lockfile diff for unexpected version or
integrity changes. Run [a clean install](@/ecosystems/npm/guides/ci-cache.md) with the old host unreachable. Keep the
original route available to existing clients until you have checked their locked URLs.
