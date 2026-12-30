//! Двойник воркера для настройки «Модели OpenCode»: отвечает на запросы о каталоге.

use canterlot_hub::session::Registry;
use canterlot_proto::worker::v1::{
    OpenCodeAgentCatalog, OpenCodeCatalogModel, OpenCodeCatalogOverview, OpenCodeModelFilter,
    OpenCodeProviderInfo, RequestOpenCodeCatalog, control_down,
};
use uuid::Uuid;

pub const CAPABILITY: &str = "opencode_catalog_v1";

/// Провайдеры `opencode-go` (2 модели) и `openrouter` (3, одна бесплатная); в worker.toml
/// включён `openrouter`.
pub fn overview(request: &RequestOpenCodeCatalog) -> OpenCodeCatalogOverview {
    overview_for(request, false)
}

fn overview_for(
    request: &RequestOpenCodeCatalog,
    with_agent_catalog: bool,
) -> OpenCodeCatalogOverview {
    let local = OpenCodeModelFilter {
        providers: vec!["openrouter".to_owned()],
        ..Default::default()
    };
    let filter = request.preview.clone().unwrap_or_else(|| local.clone());
    let all = [
        ("opencode-go/pro", false),
        ("opencode-go/flash", false),
        ("openrouter/a:free", true),
        ("openrouter/b", false),
        ("openrouter/c", false),
    ];
    let models = all
        .iter()
        .filter(|(id, free)| {
            (id.starts_with("opencode-go/") || filter.providers.iter().any(|p| p == "openrouter"))
                && (!filter.only_free || *free)
        })
        .map(|(id, _)| (*id).to_owned())
        .collect();
    let provider = |id: &str, models, free| OpenCodeProviderInfo {
        id: id.to_owned(),
        models,
        free,
    };
    OpenCodeCatalogOverview {
        request_id: request.request_id.clone(),
        error: String::new(),
        providers: vec![provider("opencode-go", 2, 0), provider("openrouter", 3, 1)],
        local: Some(local),
        models,
        agent_catalog: with_agent_catalog.then(|| OpenCodeAgentCatalog {
            models: all
                .iter()
                .map(|(id, free)| OpenCodeCatalogModel {
                    id: (*id).to_owned(),
                    free: Some(*free),
                })
                .collect(),
        }),
    }
}

/// Машина с возможностью, отвечающая на запросы, пока жив возвращённый guard.
pub struct Answering(tokio::task::JoinHandle<()>);

impl Drop for Answering {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub fn answering(registry: &Registry, machine: Uuid) -> Answering {
    answering_for(registry, machine, |request| overview_for(request, false))
}

pub fn answering_with_agent_catalog(registry: &Registry, machine: Uuid) -> Answering {
    answering_for(registry, machine, |request| overview_for(request, true))
}

fn answering_for(
    registry: &Registry,
    machine: Uuid,
    reply: fn(&RequestOpenCodeCatalog) -> OpenCodeCatalogOverview,
) -> Answering {
    let mut lease = registry.connect_for_tests(machine, &[CAPABILITY.to_owned()]);
    let registry = registry.clone();
    Answering(tokio::spawn(async move {
        while let Some(message) = lease.commands().recv().await {
            if let Some(control_down::Msg::RequestOpencodeCatalog(request)) = message.msg {
                registry.finish_opencode_catalog(machine, reply(&request));
            }
        }
    }))
}
