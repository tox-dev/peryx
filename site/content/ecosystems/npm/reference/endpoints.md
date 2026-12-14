+++
title = "HTTP endpoints"
description = "npm registry paths, methods and success responses relative to an index route."
weight = 4
+++

Prefix every path below with the configured route. For a registry at `/npm/`, request `GET /npm/@team%2fwidgets` for the
scoped package document. Its tarball URL uses the unescaped scope, for example `/npm/@team/widgets/-/widgets-1.0.0.tgz`.

## Registry and discovery

| Method | Path                                 | Purpose                                                           | Success |
| ------ | ------------------------------------ | ----------------------------------------------------------------- | ------- |
| `GET`  | `/-/ping`                            | Check the route                                                   | `200`   |
| `GET`  | `/-/whoami`                          | Identify the configured token                                     | `200`   |
| `PUT`  | `/-/user/org.couchdb.user:<user>`    | Check a token name and secret for legacy login                    | `201`   |
| `GET`  | `/-/v1/search`                       | Search readable packages                                          | `200`   |
| `POST` | `/-/npm/v1/security/advisories/bulk` | Request [bulk advisories](@/ecosystems/npm/reference/settings.md) | `200`   |

Search accepts `text`, `from` and `size`. Each search term must match. Pagination starts at zero and defaults to 20
results, with a maximum page size of 250. Access checks precede pagination.

## Packages and releases

| Method          | Path                                         | Purpose                                          | Success        |
| --------------- | -------------------------------------------- | ------------------------------------------------ | -------------- |
| `GET`           | `/<package>`                                 | Fetch the packument                              | `200`          |
| `GET`           | `/<package>/<selector>`                      | Resolve an exact version or tag                  | `200`          |
| `GET`, `HEAD`   | `/<package>/-/<file>`                        | Download or check a tarball                      | `200`          |
| `PUT`           | `/<package>`                                 | Publish a version or change deprecation warnings | `201` or `200` |
| `GET`           | `/-/package/<package>/dist-tags`             | List tags                                        | `200`          |
| `PUT`, `DELETE` | `/-/package/<package>/dist-tags/<tag>`       | Assign or remove a tag                           | `200`          |
| `GET`           | `/-/npm/v1/attestations/<package>@<version>` | Retrieve hosted provenance                       | `200`          |
| `PUT`, `DELETE` | `/<package>/-rev/<revision>`                 | Remove one version or the whole package          | `200`          |

Use a tag such as `next` or `beta`. Peryx rejects version ranges such as `v1`, `1.x` and `~v1.2` as tag names with
`400`.

Use the current `_rev` from the packument for removal. A conflicting revision returns `409`. See
[manage releases](@/ecosystems/npm/guides/publish.md) for authorization requirements.
