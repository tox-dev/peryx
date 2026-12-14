use std::sync::Arc;

use peryx_core::{DefaultIndex, Ecosystem, Lexicon};
use peryx_driver::serving::{
    CapabilityRegistrar, ClientDiscovery, CompiledEcosystemSettings, DistributedInstallContext, DistributedRuntime,
    EcosystemConfig, EcosystemDriver, EcosystemOpenApi, EcosystemRegistration, EcosystemRuntime, NameDriver,
    ProtocolDriver, RuntimeInstallContext,
};
use peryx_plugin_registry::PluginRegistration;

mod admin;
mod audit;
#[cfg(feature = "bench")]
pub mod bench;
mod cache;
mod commit;
mod openapi;
mod package;
mod protocol;
mod search;
mod store;

pub const ECOSYSTEM: Ecosystem = Ecosystem::new("npm");

struct Npm;

#[must_use]
pub fn registration() -> PluginRegistration {
    PluginRegistration {
        registration: &Npm,
        config: &Npm,
        runtime: &Npm,
        distributed_runtime: Some(&Npm),
        rate_limit_principal: Some(&Npm),
        client_discovery: Some(&Npm),
        openapi: &Npm,
        auth: None,
        browse: Some(&Npm),
        snippets: Some(&Npm),
        metadata_migration: None,
        operator_jobs: &[],
        priority: 2,
    }
}

impl EcosystemRegistration for Npm {
    fn ecosystem(&self) -> Ecosystem {
        ECOSYSTEM
    }

    fn default_indexes(&self) -> &'static [DefaultIndex] {
        &[]
    }

    fn absolute_prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn webhook_events(&self) -> &'static [&'static str] {
        &[]
    }

    fn driver(&self) -> ProtocolDriver {
        ProtocolDriver::Indexed(Arc::new(Self))
    }

    fn register_capabilities(&self, registrar: &mut dyn CapabilityRegistrar) {
        registrar.register_name(ECOSYSTEM, Arc::new(Self));
        registrar.register_browse(ECOSYSTEM, Arc::new(Self));
        registrar.register_cache(ECOSYSTEM, Arc::new(Self));
        registrar.register_cache_inspect(ECOSYSTEM, Arc::new(Self));
        registrar.register_cache_purge(ECOSYSTEM, Arc::new(Self));
        registrar.register_index_summary(ECOSYSTEM, Arc::new(Self));
        registrar.register_fsck(ECOSYSTEM, Arc::new(Self));
        registrar.register_blob_references(ECOSYSTEM, Arc::new(Self));
    }
}

impl EcosystemDriver for Npm {
    fn ecosystem(&self) -> Ecosystem {
        ECOSYSTEM
    }
}

impl NameDriver for Npm {
    fn normalize_name(&self, name: &str) -> String {
        name.to_owned()
    }
}

impl EcosystemConfig for Npm {
    fn compile_index_settings(
        &self,
        name: &str,
        settings: &toml::Table,
    ) -> Result<Option<CompiledEcosystemSettings>, String> {
        if let Some(key) = settings.keys().find(|k| k.as_str() != "audit_upstream") {
            return Err(format!(
                "compile settings for {name}: unknown field `{key}` in `[index.settings]`"
            ));
        }
        let Some(target) = settings.get("audit_upstream") else {
            return Ok(None);
        };
        let (index, source) = target
            .as_str()
            .and_then(|s| s.split_once('/'))
            .filter(|(i, s)| !i.is_empty() && !s.is_empty())
            .ok_or_else(|| format!("{name}: audit_upstream requires index/source"))?;
        Ok(Some(CompiledEcosystemSettings::new(
            ECOSYSTEM,
            (index.to_owned(), source.to_owned()),
        )))
    }
}

impl EcosystemRuntime for Npm {
    fn install(
        &self,
        context: &mut RuntimeInstallContext<'_>,
        settings: &[(&str, &CompiledEcosystemSettings)],
    ) -> Result<(), String> {
        let mut targets = audit::Targets::default();
        for (name, setting) in settings {
            targets.0.insert(
                (*name).to_owned(),
                setting
                    .value::<(String, String)>()
                    .expect("compiled npm settings")
                    .clone(),
            );
        }
        context.register_service(Arc::new(targets));
        let catalog = Arc::new(search::Catalog::new(context.upstream_routes()));
        context.register_service(catalog.clone());
        context.register_protocol(self.driver(), catalog);
        context.register_lexicon(
            ECOSYSTEM,
            &Lexicon {
                repository: "registry",
                resource: "package",
                resources: "packages",
                resource_kind: "package",
                group: "version",
                groups: "versions",
                artifact: "tarball",
                artifacts: "tarballs",
                read: "download",
                write: "publish",
            },
        );
        Ok(())
    }
}

impl EcosystemOpenApi for Npm {
    fn paths(
        &self,
        paths: utoipa::openapi::PathsBuilder,
        reads: peryx_driver::route_auth::ReadExposure,
    ) -> utoipa::openapi::PathsBuilder {
        openapi::paths(paths, reads)
    }
}

impl DistributedRuntime for Npm {
    fn install(
        &self,
        context: &mut DistributedInstallContext<'_>,
        settings: &[(&str, &CompiledEcosystemSettings)],
    ) -> Result<(), String> {
        EcosystemRuntime::install(self, context.runtime(), settings)?;
        context.register_replicated_apply(ECOSYSTEM, Arc::new(Self));
        Ok(())
    }
}

impl ClientDiscovery for Npm {
    fn discover_index(
        &self,
        index: peryx_driver::IndexDescription,
        base: Option<&peryx_driver::discovery::BaseUrl>,
    ) -> serde_json::Value {
        let mut entry = peryx_driver::discovery::minimal_entry(&index);
        entry["urls"] =
            serde_json::json!({"registry": peryx_driver::discovery::link(base, &self.client_endpoint(&index.route))});
        entry["uploads"] = index.uploads.into();
        entry
    }

    fn client_endpoint(&self, route: &str) -> String {
        let mut path = String::from("/");
        peryx_core::url_encoding::push_path(&mut path, route);
        path.push('/');
        path
    }
}

impl peryx_driver::serving::EcosystemSnippet for Npm {
    fn text(
        &self,
        base: &peryx_driver::discovery::BaseUrl,
        route: &str,
        uploads: bool,
        format: &str,
    ) -> Result<Option<String>, String> {
        if format != "npmrc" {
            return Ok(None);
        }
        let url = base.join(&self.client_endpoint(route));
        let mut snippet = format!("registry={url}\n");
        if uploads {
            let (_, path) = url.split_once(':').expect("absolute registry URL");
            snippet.push_str(path);
            snippet.push_str(":_authToken=${NPM_TOKEN}\n");
        }
        Ok(Some(snippet))
    }
}
