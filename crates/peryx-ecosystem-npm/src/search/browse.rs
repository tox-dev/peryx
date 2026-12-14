use peryx_core::url_encoding::push_component;
use peryx_core::{BrowseBadge, BrowseCell, BrowseLink, BrowsePage, BrowseProperty, BrowseRow, BrowseSection};
use peryx_driver::discovery::browse_path;
use peryx_driver::serving::ClientDiscovery;
use peryx_search::{IndexerCtx, SearchError};
use serde_json::Value;

use super::{Catalog, revoked};
use crate::Npm;
use crate::package::basename;

pub(super) fn url(route: &str, name: &str) -> String {
    let mut href = browse_path(route);
    href.push_str("&package=");
    push_component(&mut href, name);
    href
}

pub(super) fn package(
    catalog: &Catalog,
    ctx: &IndexerCtx<'_>,
    position: usize,
    name: &str,
    selected: Option<&str>,
) -> Result<Option<BrowsePage>, SearchError> {
    let route = super::Route::new(ctx, position);
    let Some((record, cached)) = catalog.resolve(ctx, &route, name, true)? else {
        return Ok(None);
    };
    let index = ctx.index_at(position);
    let package = &record.package;
    let href = url(&index.route, name);
    let mut versions = Vec::new();
    for version in package.versions.keys() {
        if let Some(digest) = record.blobs.get(version)
            && revoked(ctx, digest)?
        {
            continue;
        }
        versions.push((semver::Version::parse(version).ok(), version.as_str()));
    }
    versions.sort_unstable_by(|a, b| b.cmp(a));
    let latest = package.tags.get("latest").map(String::as_str);
    let Some(version) = selected
        .or(latest)
        .or_else(|| versions.first().map(|(_, v)| *v))
        .filter(|v| versions.iter().any(|(_, candidate)| candidate == v))
    else {
        return Ok(None);
    };
    let manifest = &package.versions[version];
    let blocked = record.blobs.contains_key(version) && !route.permits_size(&record, version);
    let mut sections = vec![
        release(&record, &index.route, version, blocked),
        version_table(&record, &href, versions),
    ];
    for (heading, field) in [
        ("Dependencies", "dependencies"),
        ("Peer dependencies", "peerDependencies"),
        ("Optional dependencies", "optionalDependencies"),
        ("Development dependencies", "devDependencies"),
    ] {
        if let Some(deps) = manifest[field].as_object().filter(|deps| !deps.is_empty()) {
            sections.push(BrowseSection::Properties {
                heading: heading.into(),
                entries: deps
                    .iter()
                    .map(|(dep, range)| BrowseProperty {
                        label: dep.clone(),
                        value: range.as_str().unwrap_or_default().into(),
                        href: None,
                    })
                    .collect(),
            });
        }
    }
    if let Some(readme) = manifest
        .get("readme")
        .or_else(|| package.fields.get("readme"))
        .and_then(Value::as_str)
    {
        let mut html = String::new();
        pulldown_cmark::html::push_html(
            &mut html,
            pulldown_cmark::Parser::new_ext(readme, pulldown_cmark::Options::ENABLE_TABLES),
        );
        sections.push(BrowseSection::Markup {
            heading: "README".into(),
            html: ammonia::Builder::default().rm_tags(&["img"]).clean(&html).to_string(),
            notice: None,
        });
    }
    Ok(Some(BrowsePage {
        title: name.into(),
        subtitle: Some(version.into()),
        summary: manifest["description"].as_str().map(str::to_owned),
        breadcrumbs: vec![
            BrowseLink {
                label: index.name.clone(),
                href: browse_path(&index.route),
            },
            BrowseLink {
                label: name.into(),
                href,
            },
        ],
        badges: [
            if cached { "cached" } else { "hosted" },
            if blocked {
                "blocked by size policy"
            } else {
                availability(ctx, &record, version)?
            },
        ]
        .map(|label| BrowseBadge {
            label: label.into(),
            ..BrowseBadge::default()
        })
        .into(),
        command: (!blocked).then(|| format!("npm install {name}@{version}")),
        sections,
        ..BrowsePage::default()
    }))
}

fn availability(
    ctx: &IndexerCtx<'_>,
    record: &crate::store::Record,
    version: &str,
) -> Result<&'static str, SearchError> {
    let Some(digest) = record.blobs.get(version) else {
        return Ok("metadata only");
    };
    Ok(ctx
        .meta
        .get_artifact_placement(digest)?
        .map_or("location unknown", |placement| placement.availability.as_str()))
}

fn release(record: &crate::store::Record, route: &str, version: &str, blocked: bool) -> BrowseSection {
    let name = &record.package.name;
    let manifest = &record.package.versions[version];
    let filename = format!("{}-{version}.tgz", basename(name));
    let root = Npm.client_endpoint(route);
    let mut entries = vec![BrowseProperty {
        label: "Tarball".into(),
        href: (!blocked).then(|| format!("{root}{name}/-/{filename}")),
        value: filename,
    }];
    for (label, field) in [
        ("License", &manifest["license"]),
        ("Deprecated", &manifest["deprecated"]),
        ("Integrity", &manifest["dist"]["integrity"]),
        ("SHA-1", &manifest["dist"]["shasum"]),
        ("Node.js", &manifest["engines"]["node"]),
    ] {
        if let Some(value) = field.as_str() {
            entries.push(BrowseProperty {
                label: label.into(),
                value: value.into(),
                href: None,
            });
        }
    }
    if record.attestations.contains_key(version) {
        entries.push(BrowseProperty {
            label: "Provenance".into(),
            value: "View attestation".into(),
            href: Some(format!("{root}-/npm/v1/attestations/{name}@{version}")),
        });
    }
    BrowseSection::Properties {
        heading: "Release".into(),
        entries,
    }
}

fn version_table(
    record: &crate::store::Record,
    href: &str,
    versions: Vec<(Option<semver::Version>, &str)>,
) -> BrowseSection {
    let package = &record.package;
    let mut tags = std::collections::HashMap::<_, Vec<_>>::new();
    for (tag, target) in &package.tags {
        tags.entry(target.as_str()).or_default().push(tag.as_str());
    }
    let rows = versions
        .into_iter()
        .map(|(_, v)| {
            let mut link = format!("{href}&version=");
            push_component(&mut link, v);
            let tags = tags.remove(v).unwrap_or_default();
            BrowseRow {
                cells: vec![
                    BrowseCell {
                        text: v.into(),
                        code: true,
                        href: Some(link),
                    },
                    BrowseCell {
                        text: tags.join(", "),
                        ..BrowseCell::default()
                    },
                    BrowseCell {
                        text: package.time.get(v).and_then(Value::as_str).unwrap_or_default().into(),
                        ..BrowseCell::default()
                    },
                    BrowseCell {
                        text: record
                            .sizes
                            .get(v)
                            .map_or_else(|| "—".into(), |size| format!("{size} B")),
                        ..BrowseCell::default()
                    },
                ],
                ..BrowseRow::default()
            }
        })
        .collect();
    BrowseSection::Table {
        heading: "Versions".into(),
        columns: vec!["Version".into(), "Tags".into(), "Published".into(), "Size".into()],
        rows,
        empty: String::new(),
    }
}
