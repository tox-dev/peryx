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

Put the publishing token in a file readable by the server and supply the same value to the publishing client through
`NPM_TOKEN`. This example allows anonymous downloads. A write token doesn't make the packages private to readers.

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
- A publish accepts one version, its tarball and an optional Sigstore bundle. Publishing an existing version returns
  HTTP 409. Use `npm dist-tag add @team/widgets@1.0.0 beta` to move a tag without replacing bytes.
- For a provenance upload, Peryx checks that the statement names the package and version and matches the tarball's
  SHA-512 digest. Clients must verify the signature and publisher identity. A stored bundle alone establishes neither.

## Manage releases

Use `npm ping` to check the route and `npm whoami` to check the token. To save an existing token with
`npm login --auth-type=legacy`, enter the configured token name as the username and its secret as the password. Rotate
or revoke the token in the server configuration. The registry doesn't create accounts or issue new credentials.

`npm search widgets` searches hosted packages and metadata already in the cache. It returns matches with a `latest` tag
that the caller can read. Peryx also indexes packages for `+search`. If a virtual index has a layer that requires
authentication, use the npm search endpoint so each layer can check the caller's access.

Use `npm deprecate @team/widgets@1.0.0 "Upgrade to 1.0.1"` to warn users while keeping existing lockfiles working. An
empty message clears the warning. Deprecation and tag changes require write access.

`npm unpublish` requires a `delete` grant and a hosted index with `volatile = true`. Removing a release breaks installs
that still depend on it. Removing the last release can expose a public package with the same name. Protect private
scopes before allowing deletion. If another publisher changes the package first, Peryx rejects the stale revision with
HTTP 409.

## Choose where to send vulnerability checks

By default Peryx sends no audit data upstream. To enable npm's bulk advisory request on the virtual registry above, add
this table to its index definition.

```toml
[index.settings]
audit_upstream = "public/npmjs"
```

The value names the cached index and one of its upstreams. Both `npm audit` and automatic audits during installation can
send package names and versions to that source. Peryx sends no client credentials and follows no redirects. It rejects
the entire request if it contains a protected name, a package hosted on a composed layer or a package pinned elsewhere.
A failed check leaves the project's vulnerability status unknown. Use a separate scanner for private packages.

## Distributed writes

In `dc` and `ha` modes, Peryx journals hosted releases, tag changes, deprecations and removals. Each node fills its own
upstream cache. In HA mode the package's home datacenter controls writes under the authority key `npm:@team/widgets`.

HTTP 503 can mean that the writer committed a release but couldn't confirm the configured durability requirement. Retry
the identical publish request to check the original commit without charging quota again. Check
`npm view @team/widgets@1.0.0` before changing the request.

See the [registry comparison](@/ecosystems/npm/registry-comparison.md) for migration checks.
