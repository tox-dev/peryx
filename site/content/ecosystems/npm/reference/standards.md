+++
title = "Standards and limits"
description = "Metadata, integrity, publication and provenance checks for npm clients."
weight = 5
+++

## Package metadata

peryx serves the full
[npm package document](https://github.com/npm/registry/blob/main/docs/responses/package-metadata.md) for both full and
install requests. It rewrites `dist.tarball` on each version. npm evaluates version ranges locally. The registry's
[selector endpoint](@/ecosystems/npm/reference/endpoints.md) accepts exact versions and tags.

## Tarballs and integrity

An upstream package document can be at most 32 MiB. A tarball must share the upstream registry's origin and contain no
credentials in its URL. Each tarball is limited to 100 MiB. A lower configured artifact limit can further restrict
uploads.

The registry accepts a single SHA-512, SHA-256 or SHA-1 digest in `dist.integrity`, or a legacy hexadecimal SHA-1
`dist.shasum`. When both fields are present, both must match. peryx stores verified bytes under their SHA-256 digest.

## Publishing and provenance

An [npm publish](https://docs.npmjs.com/cli/commands/npm-publish) request carries one semantic version, at least one tag
pointing to that version and a base64 tarball attachment. Publishing an existing version returns `409`.

A second attachment can supply a Sigstore bundle. peryx checks that the statement names the package and version and
matches the tarball's SHA-512 digest. Clients must verify the signature and publisher identity. Storing a bundle alone
establishes neither.

## Authentication and auditing

Legacy login validates an existing token. The registry does not create accounts, issue new credentials or provide
browser login. Vulnerability checks use the [bulk endpoint](@/ecosystems/npm/reference/settings.md) only when an
operator enables it.
