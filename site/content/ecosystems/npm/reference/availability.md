+++
title = "Availability behavior"
description = "Package authority keys, hosted journal entries, replica reads and retry behavior."
weight = 3
+++

The process-wide `[availability]` table selects the [coordination mode](@/core/availability/contracts.md). Omitting it
selects `none` for local commits.

| Mode   | Hosted writes                                                                                            |
| ------ | -------------------------------------------------------------------------------------------------------- |
| `none` | The local store commits the package and accounts for its quota.                                          |
| `dc`   | peryx journals hosted changes and waits for the configured durability acknowledgement.                   |
| `ha`   | The package's home datacenter controls writes. A writer must hold a valid lease for the ownership epoch. |

The authority key includes the package scope, for example `npm:@team/widgets`. Releases, tag changes, deprecations and
removals update hosted metadata. A publish also records the tarball digest and size. A replica with the metadata can
request missing hosted bytes from a peer.

## Retry a publish

HTTP `503` can mean that the writer committed a release but could not confirm durability. Check
`npm view @team/widgets@1.0.0 dist.integrity`. Retry the identical publish request to check the original commit without
charging quota twice. Repacking the project can change the digest.

## Plan for an upstream outage

Each node fills its own upstream cache. A successful install through a load balancer only checks the node that handled
the request. [Repeat the offline check](@/ecosystems/npm/guides/ci-cache.md) on each node that will serve builds.

As with the [freshness cache](@/core/availability/failover-recovery.md), a crash can lose a recent entry before the next
durable commit. After an unclean shutdown, repeat the offline check while the upstream is still reachable. Hosted
publishes follow the durability mode in the table above.
