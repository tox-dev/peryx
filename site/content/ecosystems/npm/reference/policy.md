+++
title = "Package policy"
description = "Reserve scopes and control fallback for packages, versions and tags."
weight = 2
+++

## Shadowing

A virtual index checks hosted packages before cached ones. The first match owns the entire name, including its scope.
For example, suppose `team` contains `@team/widgets@1.0.0` and `public` contains `@team/widgets@2.0.0` tagged `beta`.
The virtual route serves `1.0.0`. Neither `2.0.0` nor `beta` resolves through it.

## Protect names before publication

A missing hosted package normally allows fallback. Add this table to the virtual index to reserve the whole scope,
including names that have never existed.

```toml
[index.policy]
protected_resources = ["@team/*"]
```

The rule still applies after the last hosted version disappears. A client pointing directly at a cached route bypasses
the virtual index. Restrict that route or apply the same protection there. See
[index shadowing](@/core/repositories/indexes.md#shadowing).

## Separate read and write permissions

The `write_target` selects a hosted index. A publisher needs permission for the package on the write path. A token with
`resources = ["@team/*"]` and `actions = ["write"]` limits publishing to that scope. Anonymous reads remain possible
unless you restrict them. To remove versions, see [manage releases](@/ecosystems/npm/guides/publish.md).

## Package quotas

`max_resource_size_bytes` counts the decoded tarball sizes of all releases in a hosted package. Publishing directly to
the hosted route counts toward the total checked by a virtual route. If both routes set quotas, peryx combines the lower
limits. Audit mode admits an over-limit publish only when every layer with a quota sets `quota_audit = true`. An
enforced quota returns HTTP `507`.
