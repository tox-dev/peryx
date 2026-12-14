+++
title = "Performance"
description = "Measure metadata reads, tag resolution, cached downloads and fresh publishes."
weight = 2
+++

The npm benchmarks send requests through the in-process HTTP router. The read cases use a populated store. The publish
case uses a fresh store for each iteration. This separates registry time from npm startup, network latency and
dependency resolution.

## Comparing registries

This suite measures Peryx alone. Timing another registry over HTTP would include network overhead for only one server.

For a deployment comparison, run the [same locked install](@/ecosystems/npm/guides/ci-cache.md) against each registry.
Point the same test URL at each server in turn so the lockfile keeps working. Use the same upstream and a fresh npm
cache for every run. Measure the first install with an empty registry cache and the second with a warm registry cache.
Check the request logs to confirm that both installs fetched the same tarballs through the intended registry. See
[registry behavior](@/ecosystems/npm/registry-comparison.md) for differences that can change which server supplies a
package.

## Benchmark setup

From the repository root, run the Criterion suite in release mode.

```shell
cargo bench -p peryx-ecosystem-npm --bench registry -- --sample-size 10 --measurement-time 1 --warm-up-time 1
```

## Local results

Criterion reported these central estimates on Linux x86-64 with an AMD Ryzen 9 9950X3D2 and Rust 1.98.1. Compare changes
on the same machine and filesystem, especially for publishes that commit to disk.

| Workload                                      | Time per request |
| --------------------------------------------- | ---------------: |
| Hosted scoped package metadata                |          4.99 µs |
| Virtual index tag lookup                      |          5.07 µs |
| Cached metadata for 100 versions              |           107 µs |
| Cached 64 KiB tarball through a virtual index |          99.9 µs |
| Fresh 64 KiB publish through a virtual index  |          24.3 ms |

The cached download excludes the first upstream fetch. To measure what a build worker experiences,
[install a locked project](@/ecosystems/npm/guides/ci-cache.md) twice with separate npm caches and compare the server
requests.
