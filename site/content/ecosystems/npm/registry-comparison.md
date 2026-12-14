+++
title = "How npm registries resolve packages"
description = "How registry behavior affects lockfiles, private names, tags and offline installs."
weight = 1
+++

## What the client sees

The [npm metadata contract](https://github.com/npm/registry/blob/main/docs/responses/package-metadata.md) separates the
package document, often called a packument, from each version's tarball. The client chooses a version using tags and
ranges. It can then download the URL in `dist.tarball` without consulting the registry again. A proxy that returns the
upstream URL can appear to work until a build worker loses internet access.

Peryx returns full metadata, including dependency fields, for both full and install requests. It replaces each
`dist.tarball` with a URL on the route the client requested. For example, the encoded metadata request
`/npm/@team%2fwidgets` and the tarball request `/npm/@team/widgets/-/widgets-1.0.0.tgz` refer to the same package. The
server keeps the upstream URL for cache fills. A publisher's URL never tells Peryx where to fetch hosted bytes.

## Comparing the Peryx drivers

| Concern           | PyPI                      | OCI                                 | npm                                                                |
| ----------------- | ------------------------- | ----------------------------------- | ------------------------------------------------------------------ |
| Routing           | Index-relative Simple API | Registry-wide `/v2/` routes         | Index-relative package and tag routes                              |
| Identity          | Normalized project name   | Repository and manifest reference   | Package name including its scope                                   |
| Version selection | Clients choose from files | Clients resolve tags or digests     | Clients choose from versions and dist-tags                         |
| Writes            | Multipart file upload     | Blob uploads followed by a manifest | One JSON document with a base64 tarball                            |
| Verification      | Distribution digest       | Manifest and layer digests          | Published integrity or legacy shasum, plus a local SHA-256 address |

The npm driver follows PyPI's index routing and uses Peryx's shared ACLs, policy checks, quota reservations and blob
store. OCI illustrates why a mutable tag must stay separate from the bytes it selects. In npm a tag moves between
published versions. Removing the tag leaves the version available by number. Peryx replicates hosted npm mutations and
tarball references in the same journal as PyPI and OCI.

## Where registry behavior differs

The table compares documented behavior. See the [npm benchmarks](@/ecosystems/npm/performance.md) for measured install
times and throughput with Peryx and Verdaccio.

| Registry                                                                                                                     | Behavior to check                                                                                   | Consequence for a Peryx deployment                                                                                                 |
| ---------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------- |
| [Verdaccio](https://www.verdaccio.org/docs/uplinks/)                                                                         | Uplinks can revalidate metadata, merge versions and serve tarballs from a separate host.            | Peryx refreshes a package after its TTL and accepts same-origin tarball URLs. Check CDN-backed sources before migration.           |
| [Nexus Repository](https://help.sonatype.com/en/npm-registry.html)                                                           | A group presents ordered hosted and proxy members through one URL.                                  | Keep one client URL and choose a hosted write target explicitly. Hosted packages take precedence over cached packages.             |
| [Artifactory](https://docs.jfrog.com/artifactory/docs/local-repositories)                                                    | Priority Resolution limits metadata merging to priority repositories when they contain the package. | Peryx stops at the first hosted match. Check which versions your lockfiles need before migrating.                                  |
| [AWS CodeArtifact](https://docs.aws.amazon.com/codeartifact/latest/ug/npm-tags.html)                                         | An upstream can contribute tags to a merged set.                                                    | Recreate release channels on the hosted package. A missing tag never comes from a lower layer.                                     |
| [Azure Artifacts](https://learn.microsoft.com/en-us/azure/devops/artifacts/concepts/upstream-sources)                        | A collaborator's install saves an upstream package to a feed.                                       | Verify offline readiness with a fresh client cache. A successful metadata lookup alone leaves the tarball cold.                    |
| [GitLab](https://docs.gitlab.com/user/packages/package_registry/supported_functionality/)                                    | Misses can forward to a public registry. Removing a private package can expose a public namesake.   | Protect private names before clients make their first request. Apply the same protection to any cached route clients use directly. |
| [GitHub Packages](https://docs.github.com/en/packages/working-with-a-github-packages-registry/working-with-the-npm-registry) | Clients can route a scope to an organization registry.                                              | Check project and user `.npmrc` scope settings. A scope override can bypass the virtual URL.                                       |
| [Gitea](https://docs.gitea.com/usage/packages/npm/)                                                                          | Its npm command set includes search, unpublish and tag management.                                  | Grant deletion separately. Search covers hosted packages and cached metadata with a latest tag.                                    |

## Why a hosted package hides upstream versions

Suppose you host `@team/widgets@1.0.0` and an upstream publishes `1.9.0` under the same name. If both versions appear in
the metadata, npm can select the upstream release for `^1.0.0`. The npm driver applies
[shadowing](@/core/repositories/indexes.md#shadowing) to the entire package name so that only your hosted releases can
satisfy that range.

Artifactory can give a local repository priority, but it can still merge versions from several priority repositories.
Before switching,
[compare the versions on both routes](@/ecosystems/npm/migration/artifactory-nexus.md#check-for-merged-versions). To
protect a private name before the first publish or after the last version is removed,
[reserve its scope](@/ecosystems/npm/reference/policy.md).

## Testing a migration

Follow the [cutover guide](@/ecosystems/npm/migration/from-registry.md) and check the following cases before retiring
the old route.

1. Publish a scoped package with a prerelease tag. Confirm that `npm view` returns a tarball URL on the virtual route.
1. Install by tag, move the tag and run `npm ci` with the original lockfile. The locked version must stay unchanged.
1. Install an upstream dependency, restart offline and repeat with an empty client cache. Check that a version whose
   tarball was never fetched fails.
1. Try a missing protected name and inspect upstream request logs. The upstream should receive no request. Also test a
   hosted package with a version available only upstream. Both checks matter because the first covers a missing name and
   the second covers a missing version.
