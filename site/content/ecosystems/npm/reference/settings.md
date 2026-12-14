+++
title = "Index settings"
description = "Configure the optional bulk advisory upstream and understand what leaves the registry."
weight = 1
+++

The only npm-specific setting is `audit_upstream`. Omit it to keep audit requests local. The bulk advisory endpoint then
returns `404`. Normal upstream package requests still work.

## Enable bulk advisories

On the virtual index from the [team registry tutorial](@/ecosystems/npm/tutorials/team-registry.md), add the following
table after `[index.policy]`.

```toml
[index.settings]
audit_upstream = "public/npmjs"
```

The value is `<cached index name>/<upstream name>`. The cached index must belong to the requested route. An unavailable
source or offline proxy returns `503`.

## Data sent upstream

Both `npm audit` and automatic audits during installation can send package names and versions to that source. For
example, a request for one version carries this JSON body.

```json
{
  "is-number": [
    "7.0.0"
  ]
}
```

peryx checks read permissions and cache policy for each name. It rejects the whole request if it includes a protected
name, a package hosted on a composed layer or a package pinned elsewhere. It sends no client credentials and follows no
redirects. Use a separate scanner for private packages.

The endpoint accepts plain or gzip-compressed JSON. The encoded request, decoded request and response each have an 8 MiB
limit. An unsupported request encoding returns `415`.

## Cache freshness

The [server cache settings](@/core/operations/configuration.md) set an upper bound on metadata freshness. npm honors
shorter upstream lifetimes, including zero. Online, `no-cache` forces a new request and `must-revalidate` prevents stale
reuse after expiry. An upstream `404` removes that source's record. Responses marked `private` or `no-store` stay out of
the shared cache.

Offline mode serves stored metadata regardless of age. Verified tarballs remain available while the package references
them. If a cached tarball disappears, an online request fetches it again and checks its integrity.
