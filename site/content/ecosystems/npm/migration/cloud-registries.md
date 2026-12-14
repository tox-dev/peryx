+++
title = "From cloud registries"
description = "Move scoped packages and CI credentials from GitHub Packages, GitLab, CodeArtifact or Azure Artifacts."
weight = 4
[extra]
logos = [ "logos/gitlab.svg"]
+++

Start with the [registry comparison](@/ecosystems/npm/registry-comparison.md). Identify the packages your team publishes
and those your provider saves from an upstream. Move the first group to a hosted index. For the second group, confirm
that the upstream still serves each locked release before relying on a fresh cache.

## Check scope overrides

For GitHub Packages and GitLab, look for scope bindings in project and user `.npmrc` files. To move only `@team` to
peryx, set the scope and its credential path together.

```ini
@team:registry=https://packages.example.org/npm/
//packages.example.org/npm/:_authToken=${NPM_TOKEN}
```

Unscoped dependencies still use the default registry. To route them through the same virtual index, also set
`registry=https://packages.example.org/npm/`. Remove obsolete token entries once the old route is no longer in use.

## Verify release channels and cache contents

For CodeArtifact, compare `npm dist-tag ls` on both routes. A hosted package in peryx cannot borrow a tag from an
upstream version. For Azure Artifacts, check each locked tarball through the new route with an empty client cache. An
artifact saved in the original feed may have disappeared from its source.

## Switch CI authentication

Replace provider-specific login steps with a peryx token from the CI secret store. Check `npm whoami` against the
intended registry and [test the cutover](@/ecosystems/npm/migration/from-registry.md) before retiring the previous
credentials.
