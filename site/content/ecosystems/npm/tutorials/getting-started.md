+++
title = "Getting started"
description = "Cache an npm package and verify the tarball URL in a lockfile."
weight = 1
+++

You need Node.js, npm and a [peryx binary](@/core/start/installation.md) with npm support. Use an empty directory and
leave the server running while you try the client commands in a second terminal.

## Start a cached index

Save this as `peryx.toml`.

```toml
[[index]]
name = "public"
ecosystem = "npm"

[[index.upstream]]
name = "npmjs"
url = "https://registry.npmjs.org/"
```

```shell
peryx config check -c peryx.toml
peryx serve -c peryx.toml --data-dir ./peryx-data
```

## Fetch the metadata

In the second terminal, create a project. Set its registry locally so other projects keep their own settings.

```shell
mkdir consumer
cd consumer
npm init -y
npm config set registry http://127.0.0.1:4433/public/ --location=project
npm ping
npm view is-number@7.0.0 dist.tarball
```

The URL should end in `/public/is-number/-/is-number-7.0.0.tgz`. At this point peryx has the package metadata. The next
step fetches the bytes.

## Install and inspect the lockfile

```shell
npm install --ignore-scripts --no-audit --cache ./first-cache is-number@7.0.0
node -p "require('./package-lock.json').packages['node_modules/is-number'].resolved"
```

Check that the lockfile points to the same peryx URL. Keep this project for the
[offline check](@/ecosystems/npm/guides/ci-cache.md), or stop the server and
[add a hosted index](@/ecosystems/npm/tutorials/team-registry.md).
