+++
title = "From Verdaccio"
description = "Translate uplinks, package rules and private scopes into peryx indexes."
weight = 3
+++

For each Verdaccio uplink, record its registry URL and the package patterns that use it. Compare these with the
[cached index](@/ecosystems/npm/tutorials/getting-started.md) and route each package to an allowed upstream. Test scoped
names separately from unscoped names.

## Keep private names local

For a private scope with no proxy fallback, create a hosted index and reserve the scope on the virtual route with
[protected resources](@/ecosystems/npm/reference/policy.md). Check both a missing private name and a missing version of
an existing private package. Neither request should reach an uplink.

## Recreate access and tags

Issue peryx access tokens with the required package grants. Replace the old host and path in each publisher's `.npmrc`.
Compare `npm dist-tag ls` and the integrity of each locked release before
[switching the project](@/ecosystems/npm/migration/from-registry.md).
