+++
title = "npm"
description = "Publish private packages and cache upstream downloads behind one npm registry URL."
weight = 3
sort_by = "weight"
template = "section.html"
[extra]
logos = [ "logos/npm.svg"]
+++

Use a hosted index for private packages and a cached index for dependencies from the
[npm registry](https://registry.npmjs.org/). Give clients one virtual URL so that a lockfile created on a developer's
machine also works on a build worker with access to the same registry.

## Configure a team registry

Set `availability.mode = "none"` (the default). Put the publishing token in a file readable by the server and supply the
same value to the publishing client through `NPM_TOKEN`. This example allows anonymous downloads. A write token doesn't
make the packages private to readers.

```toml
[[index]]
name = "public"
ecosystem = "npm"

[[index.upstream]]
name = "npmjs"
url = "https://registry.npmjs.org/"

[[index]]
name = "team"
ecosystem = "npm"
hosted = true

[[index.access_token]]
name = "release"
secret_file = "/run/secrets/npm-token"
resources = ["@team/*"]
actions = ["write"]

[[index]]
name = "npm"
ecosystem = "npm"
layers = ["team", "public"]
write_target = "team"

[index.policy]
protected_resources = ["@team/*"]
```

Put these lines in the publishing project's `.npmrc`. Adjust both paths if you change the route. Readers with anonymous
access need only the first line.

```ini
registry=http://127.0.0.1:4433/npm/
//127.0.0.1:4433/npm/:_authToken=${NPM_TOKEN}
```

Use HTTPS when sending credentials over a network. From a package directory with `"name": "@team/widgets"` and a new
version, run `npm publish`. In a consuming project, run `npm install @team/widgets`. Commit the lockfile and run
`npm ci` on build workers. Existing lockfiles may still point to another registry. Check their `resolved` URLs before
disabling upstream access.

## Resolution and limits

- A virtual read uses the first matching package in hosted-first order. If `team` has only version 1.0.0, a request for
  2.0.0 of that package fails even if `public` has it. The protection rule also keeps unpublished `@team` names off the
  public registry when clients use the virtual route.
- A cached read fetches package metadata first. Only a tarball request stores the bytes. Warm every required version
  before going offline. A tarball must share the registry's origin and pass the integrity check. Upstream metadata is
  limited to 32 MiB and each tarball to 100 MiB.
- A publish accepts one version and one attachment. Publishing an existing version returns HTTP 409. Use
  `npm dist-tag add @team/widgets@1.0.0 beta` to move a tag without replacing bytes. Tag changes require write access.
- Peryx supports `npm ping`, `npm view`, installs, publishes and tag management. It does not provide npm login,
  unpublish, provenance uploads, search or vulnerability audit endpoints. Run vulnerability checks separately.
  Distributed availability modes reject npm indexes at startup.

See the [registry comparison](@/ecosystems/npm/registry-comparison.md) for the tradeoffs behind these choices.
