use peryx_driver::openapi::{parameter, query_param, route_param};
use peryx_driver::route_auth::{ReadExposure, RouteAuth};
use serde_json::json;
use utoipa::openapi::path::{HttpMethod, OperationBuilder, ParameterIn, PathItemBuilder};
use utoipa::openapi::{PathsBuilder, ResponseBuilder};

type Endpoint = (HttpMethod, RouteAuth, &'static str);

pub fn paths(mut paths: PathsBuilder, reads: ReadExposure) -> PathsBuilder {
    use HttpMethod::{Delete, Get, Head, Post, Put};
    let read = RouteAuth::Read(reads);
    let write = RouteAuth::Write;
    let public = RouteAuth::Read(ReadExposure::Public);
    let protected = RouteAuth::Read(ReadExposure::Protected);
    let routes: &[(&str, &[Endpoint])] = &[
        ("/{route}/-/ping", &[(Get, public, "Check registry availability")]),
        (
            "/{route}/-/whoami",
            &[(Get, protected, "Identify the configured access token")],
        ),
        (
            "/{route}/-/user/org.couchdb.user:{user}",
            &[(Put, public, "Log in with a configured token name and secret")],
        ),
        (
            "/{route}/-/v1/search",
            &[(Get, read, "Search hosted and cached package metadata")],
        ),
        (
            "/{route}/-/npm/v1/security/advisories/bulk",
            &[(
                Post,
                read,
                "Check dependency versions against the configured advisory source",
            )],
        ),
        (
            "/{route}/-/npm/v1/attestations/{spec}",
            &[(Get, read, "Fetch a publisher's provenance bundle")],
        ),
        (
            "/{route}/{package}",
            &[
                (Get, read, "Get npm package metadata"),
                (Put, write, "Publish a version or update deprecation warnings"),
            ],
        ),
        (
            "/{route}/{package}/{selector}",
            &[(Get, read, "Get a version by number or tag")],
        ),
        (
            "/{route}/{package}/-/{file}",
            &[
                (Get, read, "Download a package tarball"),
                (Head, read, "Check a package tarball"),
            ],
        ),
        (
            "/{route}/{package}/-rev/{revision}",
            &[
                (Put, write, "Unpublish one version with a delete grant"),
                (Delete, write, "Unpublish a package with a delete grant"),
            ],
        ),
        (
            "/{route}/-/package/{package}/dist-tags",
            &[(Get, read, "List distribution tags")],
        ),
        (
            "/{route}/-/package/{package}/dist-tags/{tag}",
            &[
                (Put, write, "Assign a distribution tag"),
                (Delete, write, "Remove a distribution tag"),
            ],
        ),
    ];
    for &(path, methods) in routes {
        let mut item = PathItemBuilder::new();
        for (method, auth, summary) in methods {
            let operation = operation(path, *auth, summary);
            let status = if path.ends_with("{user}") { "201" } else { "200" };
            let mut operation = operation.response(status, ResponseBuilder::new().description(*summary));
            if path.ends_with("/{package}") && *method == Put {
                operation = operation
                    .response("201", ResponseBuilder::new().description("Published a new version"))
                    .response(
                        "409",
                        ResponseBuilder::new().description("Version already published or stale revision"),
                    );
            }
            item = item.operation(method.clone(), operation);
        }
        paths = paths.path(path, item.build());
    }
    paths
}

fn operation(path: &str, auth: RouteAuth, summary: &str) -> OperationBuilder {
    let mut operation = auth
        .operation(ResponseBuilder::new().description("Supply a registry access token"))
        .tag("npm")
        .summary(Some(summary))
        .parameter(route_param());
    for (name, description, example) in [
        (
            "package",
            "Package name with an optional encoded scope",
            "@team%2fwidgets",
        ),
        ("selector", "Version or distribution tag", "latest"),
        ("tag", "Distribution tag", "beta"),
        ("file", "Tarball filename", "widgets-1.0.0.tgz"),
        (
            "revision",
            "Current package revision",
            "d75dca06-2176-4b23-9230-83446f162318",
        ),
        ("spec", "Package name and version", "widgets@1.0.0"),
        ("user", "Configured token name", "release"),
    ] {
        if path.contains(&format!("{{{name}}}")) {
            operation = operation.parameter(parameter(name, ParameterIn::Path, description, json!(example)));
        }
    }
    if path.ends_with("/search") {
        operation = operation
            .parameter(query_param("text", "Search terms", json!("widgets")))
            .parameter(query_param("size", "Maximum results", json!(20)))
            .parameter(query_param("from", "Number of matches to skip", json!(0)));
    }
    operation
}
