+++
title = "Performance"
description = "Compare npm installs, tarball throughput and metadata latency on Peryx, Verdaccio, Nexus, GitLab and Gitea."
weight = 2
+++

For packages you publish yourself, see [hosted registries](#hosted-registries). The proxy results below cover cold and
warm caches.

A cold `npm ci` took **274 ms** through Peryx and **275 ms** through Verdaccio. The ranges overlapped. With four
simultaneous cold installs, Peryx finished in **297 ms** and Verdaccio in **321 ms**. With warm caches the two servers
finished within 3 ms of each other for both client counts.

Verdaccio served the first TypeScript tarball faster at **234 MB/s** versus **180 MB/s**. With eight warm streams, Peryx
served **9,937 MB/s** versus **2,983 MB/s**. The [cache fill profile](#where-a-cold-download-spends-time) shows where
Peryx spent time before the optimization.

## Compared registries

The same `npm ci` clients connect over loopback to a Peryx cached index, a Verdaccio proxy or the local upstream
directly. **Direct** is a local HTTP fixture in the benchmark process. It keeps tarball bytes and a one-version metadata
document in memory. It serializes that document for each request. The runner downloads the packages from npmjs.org
before timing starts.

A warm Peryx request still checks access and policy, loads the package record and checks freshness. For metadata it
rewrites tarball URLs to point at the requested index. For a download it checks revocation and reads the stored blob.
The fixture skips this work. At 500 requests per second the median metadata response took **36 µs** from the fixture and
**75 µs** from Peryx. A warm install took **243 ms** directly and **244 ms** through Peryx. In both cases npm verifies,
unpacks and writes the same files. A remote upstream adds network time on a miss.

Each proxy table shows the median of six rounds. Server order rotates so each server runs first twice. A ratio of `2x`
means twice the Peryx value. Lower times and higher rates are better. Green cells include results whose ranges overlap
the fastest result. Hover over a cell to see its range. The file `site/data/ecosystems/npm/bench/report.toml` contains
every sample.

## Locked installs

The runner downloads five pinned tarballs from npm before timing starts and checks each SHA-512 digest. It serves one
version per package with minimal metadata. The lockfile pins TypeScript 5.9.3, Lodash 4.17.21, Prettier 3.6.2, React
19.2.0 and `@types/estree` 1.0.8. Only the registry URL changes between clients.

Each round starts a fresh server with an empty store. The first install fills the registry cache. The second uses a new
project directory and an empty npm cache against the same server. The runner rejects a warm install if the proxy asks
the fixture for package data again. Both passes disable lifecycle scripts, funding messages and audit requests.

{{<bench file="install" owner="npm" />}}

## Concurrent CI

Four clients install the same lockfile at once, each with a separate npm cache. The timer stops when the last client
finishes. The cold pass measures a burst against an empty registry. The warm pass repeats the burst with four fresh
clients.

{{<bench file="parallel" owner="npm" />}}

## Tarball throughput

The HTTP client fetches the TypeScript tarball once through an empty cache and verifies its digest. Each warm row
transfers 32 copies, first sequentially and then with eight downloads in flight. The client checks every copy against
the first. Rates use compressed bytes and decimal MB/s.

The order reverses after the first download. On a miss Peryx fetches the whole tarball, verifies its digest and commits
it to storage before replying. A hit reads the stored bytes. The eight-stream figure is the combined rate across all
clients on loopback. A deployment over a 1 Gbit/s link has a ceiling of 125 MB/s before protocol overhead.

{{<bench file="throughput" owner="npm" />}}

## Where a cold download spends time

We timed the TypeScript cache fill in eight separate `npm ci` runs on the
[original implementation](https://github.com/gaborbernat/peryx/blob/8be27dba1e05e86f8141aee991cb34c40198e688/crates/peryx-ecosystem-npm/src/cache.rs).
Each run started with an empty registry. The timer started just before the upstream tarball request, after metadata
resolution, and stopped when Peryx saved the package record. The measurements include time waiting for other packages to
write to the same store. They exclude sending the response to npm.

| Step before optimization                    |  Median |        Range |
| ------------------------------------------- | ------: | -----------: |
| Fetch the tarball from the local fixture    |  6.2 ms |  0.8–12.0 ms |
| Verify npm integrity and shasum             |  4.9 ms |   4.8–5.1 ms |
| Compute a separate SHA-256 digest           |  1.6 ms |   1.6–1.7 ms |
| Check revocation, stage and commit the blob | 18.1 ms | 14.8–27.0 ms |
| Record placement and save package metadata  | 20.9 ms | 17.4–23.0 ms |
| Whole cache fill                            | 52.0 ms | 44.2–57.1 ms |

The median of each step can come from a different run.
[Verdaccio's tarball handler](https://unpkg.com/@verdaccio/store@9.0.0-next-9.49/build/storage.js) streams data to the
client while writing the cache. Peryx can reject a bad upstream digest before the client receives any bytes. It now
shares the download buffer with the staging writer, so large writes can start during verification. It uses the writer's
SHA-256 digest for the revocation check.

When a lockfile sends the client straight to a tarball, Peryx can save the package metadata and the tarball location in
one local transaction. That avoids writing the same package twice. A crash can require a
[cache refill](@/ecosystems/npm/reference/availability.md#plan-for-an-upstream-outage).

## Metadata throughput

Each row primes one package and checks its integrity field. Eight concurrent requests then fetch 1,000 package documents
in total. The scoped request uses `@types%2festree`. The unscoped request uses `typescript`. Both documents have one
version, so these rates describe small responses. For a larger document, see the
[100-version case](#in-process-benchmarks).

{{<bench file="endpoints" owner="npm" />}}

## Tail latency

The client schedules 1,000 requests for warm TypeScript metadata at two-millisecond intervals. **Response** measures
from the start of the HTTP request until the full body arrives. **Scheduled** starts at the intended send time, so a
late wake-up in the load generator counts toward latency. Both rows use the same requests. Each cell summarizes the
per-round percentile.

At 500 requests per second the p99 response took **207 µs** through Peryx and **1,153 µs** through Verdaccio. Including
scheduling delays puts the p99 at 1,829 µs and 2,377 µs respectively. Peryx peaked at 82 MB of resident memory and
Verdaccio at 193 MB, taking the median of each server's six peaks.

{{<bench file="load" owner="npm" />}}

## Hosted registries

We published the five pinned packages to each registry and ran one untimed install per server. The following tables show
medians over five rounds, rotating the first server each round. The servers stayed running and each client started with
an empty npm cache. These measurements cover anonymous reads. They exclude publication time.

Peryx 2026.1118.1 and Verdaccio 7.2.0 ran on the host. Nexus Repository OSS 3.70.4-02, GitLab CE 19.6.3 and Gitea 28.4.0
ran in separate containers on the same machine. Traffic to those three crossed a Docker bridge. GitLab used two Puma
workers. Server configuration and the network path can both affect the comparison. The runner has no process IDs for
external servers, so it omits CPU and memory rows.

Artifactory OSS 7.161.26 listed the local npm repository, but authenticated publication to the
[documented npm endpoint](https://docs.jfrog.com/artifactory/docs/npm-repositories) returned HTTP 404. We could not run
the same workload there.

### Hosted installs

Nexus had the lowest median for one install and Peryx for four. The ranges for Peryx, Nexus and Verdaccio overlapped in
both tests.

{{<bench file="hosted_install" owner="npm" />}}

{{<bench file="hosted_parallel" owner="npm" />}}

### Hosted tarballs

Peryx led on one stream. With eight streams Nexus reached **8,400 MB/s** and Peryx **7,702 MB/s**. Peryx varied from
1,391 to 9,725 MB/s across the five rounds.

{{<bench file="hosted_throughput" owner="npm" />}}

### Hosted metadata

Peryx served **67,784 requests/s** for TypeScript metadata. GitLab served **183 requests/s** with eight requests in
flight. The latency test offered 500 requests/s, so requests queued on this GitLab instance. Its p99 of **3.56 s**
includes that wait. Use a lower request rate to measure GitLab latency under lighter load.

{{<bench file="hosted_endpoints" owner="npm" />}}

{{<bench file="hosted_load" owner="npm" />}}

## Benchmark host

The runner samples the server process tree every 200 ms during the two-second latency test. Shorter workloads can finish
before the first sample. CPU time and peak resident memory exclude npm and the upstream. The direct column has no
separate proxy process.

{{<machine file="ecosystems/npm/bench/machine.toml" />}}

## Reproducing

Run from the repository root with Node.js 26.13.1, npm 11.20.0 and Rust 1.98.1. Put Verdaccio's own executable first on
`PATH` because its CLI dependency also installs a command called `verdaccio`.

```shell
npm install --prefix .tox/bench/npm --ignore-scripts --no-audit --no-fund verdaccio@7.2.0
export PATH="$PWD/.tox/bench/npm/node_modules/verdaccio/bin:$PATH"
verdaccio --version
cargo run --locked --profile bench -p peryx-ecosystem-npm --features bench --bin peryx-bench-npm -- \
  --rounds 6 --scratch "$PWD/.tox/bench/scratch" \
  --machine-report .tox/bench/machine.toml --report .tox/bench/report.toml
```

Use `--only peryx,verdaccio` to omit the direct baseline. For a closer estimate of build times on your network,
[repeat the locked install with your own project](@/ecosystems/npm/guides/ci-cache.md).

### Running the hosted comparison

Use isolated registries with anonymous reads and no upstream forwarding. Publish the original tarballs listed in
`crates/peryx-ecosystem-npm/src/bench/fixture.rs` without repacking them. Each publish document has one version, a
`latest` tag and a base64 attachment named `<name>-<version>.tgz`. Include the scope in the attachment key for
`@types/estree`. GitLab uses that full key in its project download URL. The runner checks each tarball against its
pinned SHA-512 digest and rejects redirects before it starts timing.

Set the variables below to the registry roots you would pass to `npm ci --registry`. For GitLab use the project endpoint
ending in `/api/v4/projects/<id>/packages/npm`. Leave out servers you do not have. To include an npm-enabled Artifactory
instance, add `--hosted "artifactory=$ARTIFACTORY_URL"`.

```shell
cargo run --locked --profile bench -p peryx-ecosystem-npm --features bench --bin peryx-bench-npm -- \
  --rounds 5 --scratch "$PWD/.tox/bench/scratch" --skip machine --report .tox/bench/hosted.toml \
  --hosted "peryx=$PERYX_URL" --hosted "verdaccio=$VERDACCIO_URL" --hosted "nexus=$NEXUS_URL" \
  --hosted "gitlab=$GITLAB_URL" --hosted "gitea=$GITEA_URL"
```

## In-process benchmarks

Criterion measures the Peryx router separately from the HTTP comparison. The publish case uses a fresh store for each
iteration. The read cases use a populated store.

```shell
cargo bench -p peryx-ecosystem-npm --bench registry -- --sample-size 10 --measurement-time 1 --warm-up-time 1
```

Criterion reported these central estimates on Linux x86-64 with an AMD Ryzen 9 9950X3D2 and Rust 1.98.1. Compare changes
on the same machine and filesystem, especially for publishes that commit to disk.

| Workload                                      | Time per request |
| --------------------------------------------- | ---------------: |
| Hosted scoped package metadata                |          4.99 µs |
| Virtual index tag lookup                      |          5.07 µs |
| Cached metadata for 100 versions              |           107 µs |
| Cached 64 KiB tarball through a virtual index |          99.9 µs |
| Fresh 64 KiB publish through a virtual index  |          24.3 ms |

### Selecting one of 100 versions

A request for `/all/external/latest` returns one manifest. The
[earlier implementation](https://github.com/gaborbernat/peryx/blob/999a142245210fa9bdbd12f3e71d1e250e7aa6e2/crates/peryx-ecosystem-npm/src/protocol.rs#L202-L215)
rewrote all 100 tarball URLs and cloned the selected manifest. Peryx now resolves the tag first and rewrites only the
selected manifest. Both builds still read and decode the full package record.

We ran the same Criterion case on one CPU core in the order old, new, new, old. With 50 samples per run, the old build
took **105.1 µs** and **91.9 µs** per request. The new build took **79.9 µs** and **81.2 µs**. Shorter 30-sample runs
varied more, with one pair within 2 µs. Other builds ran on the same host during this comparison.

```shell
cargo bench -p peryx-ecosystem-npm --bench registry -- npm_cached_latest_100_versions \
  --sample-size 50 --measurement-time 5 --warm-up-time 1
```
