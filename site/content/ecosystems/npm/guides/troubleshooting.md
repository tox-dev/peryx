+++
title = "Troubleshooting"
description = "Diagnose registry routing, publish conflicts, cache misses and blocked advisory requests."
weight = 3
+++

## The client contacts the wrong registry

Check `npm config get registry`, `npm config get @team:registry` and the lockfile's `resolved` URLs from the failing
project. Compare `npm view @team/widgets@1.0.0 dist.tarball` with the expected route. A successful `npm ping` only
checks the registry endpoint.

## The route works but a package fails

| Response            | Check                                                                                                                            |
| ------------------- | -------------------------------------------------------------------------------------------------------------------------------- |
| `401`               | Run `npm whoami` and match the token entry to the registry host and path.                                                        |
| `403`               | Check grants and protected names. The team tutorial deliberately rejects `@team/missing` before contacting npmjs.                |
| `404`               | Check for a hosted package shadowing an upstream version, a missing tag or a tarball that was never cached before going offline. |
| `409`               | Check the published version and current `_rev`. A stale removal request and a duplicate publish both conflict.                   |
| `413`               | Compare the decoded tarball size with the [upload limits](@/ecosystems/npm/reference/standards.md).                              |
| `502`               | Check upstream connectivity, the tarball origin and the published integrity value.                                               |
| `503` after publish | [Check the commit](@/ecosystems/npm/reference/availability.md) before changing the version or tarball.                           |

## Search or audit returns no useful result

`npm search` only lists local records with a resolvable `latest` tag. Try `npm view` with an explicit version. For
`npm audit`, check the [advisory settings](@/ecosystems/npm/reference/settings.md). A rejected request leaves
vulnerability status unknown.
