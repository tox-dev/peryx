+++
title = "Manage releases"
description = "Authenticate a publisher, move distribution tags, deprecate versions and remove releases."
weight = 2
+++

Use the `widgets` project from the [team registry tutorial](@/ecosystems/npm/tutorials/team-registry.md). Supply
`NPM_TOKEN` from your secret store. Use HTTPS when credentials cross the network.

## Check the destination

```shell
npm config get registry
npm config get @team:registry
npm whoami
```

A scope-specific registry can override the default. Check `publishConfig.registry` in `package.json` too. The token
entry in `.npmrc` must match the destination host and path.

For an interactive session without an environment-based token entry, use
`npm login --auth-type=legacy --registry=https://packages.example.org/npm/`. Enter the configured token name as the
username and its secret as the password. npm saves the credential locally. Rotate or revoke it on the server.

## Stage a release

From a clean working tree, change the package version and publish under a separate tag. Existing users of `latest` keep
the previous version.

```shell
npm version 1.1.0 --no-git-tag-version --ignore-scripts
npm publish --tag beta --ignore-scripts
npm view @team/widgets@beta version
npm dist-tag ls @team/widgets
```

After testing `1.1.0`, promote the same tarball.

```shell
npm dist-tag add @team/widgets@1.1.0 latest
npm dist-tag rm @team/widgets beta
```

## Warn consumers or remove a version

Use `npm deprecate @team/widgets@1.0.0 "Upgrade to 1.1.0"` to warn users while keeping existing lockfiles working. An
empty message clears the warning. Deprecation and tag changes require `write` access.

`npm unpublish @team/widgets@1.0.0` requires a `delete` grant and a hosted index with `volatile = true`. The tutorial
grants neither. Removing a release breaks installs pinned to that version. Before removing the last version,
[reserve the name](@/ecosystems/npm/reference/policy.md) to prevent upstream fallback. If another publisher changed the
package, fetch the current metadata and review it before trying again.
