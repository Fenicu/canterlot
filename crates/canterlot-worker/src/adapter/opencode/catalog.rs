//! Чтение `GET /api/model`. Ответ несёт `settings.apiKey` открытым текстом, поэтому
//! отсюда выходит только перечисленное, а сам ответ не хранится и не журналируется.

use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

/// Провайдер, который в каталоге всегда: подписка владельца (решение 2 спеки).
pub const GO_PROVIDER: &str = "opencode-go";
/// Усилие модели без вариантов: форма и хаб требуют хотя бы одно значение.
pub const NO_VARIANT: &str = "default";

/// Запись каталога машины, идентификатор `provider/model`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ModelEntry {
    pub id: String,
    pub title: String,
    pub efforts: Vec<String>,
    pub images: Option<bool>,
    pub context_window: Option<u64>,
    /// Все цены нулевые; `None`: цен нет или модель входит в подписку.
    pub free: Option<bool>,
}

/// Что из доступных моделей попадает в каталог машины: ключи `[opencode]` из worker.toml
/// или настройка из приложения, которая их заменяет.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Filter {
    /// Провайдеры сверх [`GO_PROVIDER`].
    pub providers: Vec<String>,
    /// Шаблоны по провайдеру: пустой список — ничего, отсутствие записи — все.
    #[serde(default)]
    pub provider_models: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub only_free: bool,
    #[serde(default)]
    pub default_model: Option<String>,
}

impl Filter {
    pub fn from_config(cfg: &crate::config::OpenCodeConfig) -> Self {
        Self {
            providers: cfg.providers.clone(),
            provider_models: cfg.provider_models.clone(),
            only_free: false,
            default_model: cfg.default_model.clone(),
        }
    }

    /// Провайдер попадает в каталог: Go всегда, остальные по списку.
    pub fn lists(&self, provider: &str) -> bool {
        provider == GO_PROVIDER || self.providers.iter().any(|name| name == provider)
    }

    /// Одна проверка для worker.toml и для настройки из приложения. Ошибка называет
    /// провайдера и шаблон, если виноват он; без шаблона провайдер не перечислен.
    pub fn check(&self) -> Result<(), (String, Option<String>)> {
        for (provider, patterns) in &self.provider_models {
            if !self.lists(provider) {
                return Err((provider.clone(), None));
            }
            if let Some(pattern) = patterns
                .iter()
                .find(|pattern| pattern_parts(pattern).is_none())
            {
                return Err((provider.clone(), Some(pattern.clone())));
            }
        }
        Ok(())
    }

    fn keeps(&self, entry: &ModelEntry) -> bool {
        let Some((provider, id)) = entry.id.split_once('/') else {
            return false;
        };
        self.lists(provider)
            // Подписка Go уже оплачена: «только бесплатные» её модели не убирает.
            && (!self.only_free || provider == GO_PROVIDER || entry.free == Some(true))
            && self
                .provider_models
                .get(provider)
                .is_none_or(|patterns| patterns.iter().any(|pattern| match_pattern(pattern, id)))
    }
}

/// Окно контекста по идентификатору `provider/model`; в событиях его нет.
pub fn context_windows(models: &Value) -> HashMap<String, u64> {
    models
        .get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|model| {
            let provider = model.get("providerID")?.as_str()?;
            let id = model.get("id")?.as_str()?;
            let window = model.pointer("/limit/context")?.as_u64()?;
            Some((format!("{provider}/{id}"), window))
        })
        .collect()
}

fn variants_of(model: &Value) -> Vec<String> {
    model
        .get("variants")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|variant| variant.get("id")?.as_str().map(str::to_owned))
        .collect()
}

fn qualified(model: &Value) -> Option<String> {
    let provider = model.get("providerID")?.as_str()?;
    let id = model.get("id")?.as_str()?;
    Some(format!("{provider}/{id}"))
}

// `None`: ответ не говорит о вводе модели, это не то же, что запрет.
fn accepts_images(model: &Value) -> Option<bool> {
    model
        .pointer("/capabilities/input")?
        .as_array()
        .map(|input| input.iter().any(|kind| kind == "image"))
}

// Подписка Go платная, хотя её модели идут с нулевыми ценами: метка вводила бы в
// заблуждение. Бесплатность там видна только по имени модели: суффикс `-free`.
// Пустой список и неполная запись о цене ничего не говорят.
fn is_free(model: &Value) -> Option<bool> {
    if model.get("providerID").and_then(Value::as_str) == Some(GO_PROVIDER) {
        let id = model.get("id").and_then(Value::as_str)?;
        return id.ends_with("-free").then_some(true);
    }
    let tiers = model.get("cost")?.as_array()?;
    let mut unknown = tiers.is_empty();
    for tier in tiers {
        for side in ["input", "output"] {
            match tier.get(side).and_then(Value::as_f64) {
                Some(price) if price != 0.0 => return Some(false),
                Some(_) => {}
                None => unknown = true,
            }
        }
    }
    (!unknown).then_some(true)
}

/// Какие модели принимают картинки: остальным файл уходит путём в тексте.
pub fn image_support(models: &Value) -> HashMap<String, bool> {
    models
        .get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|model| Some((qualified(model)?, accepts_images(model)?)))
        .collect()
}

/// Варианты всех доступных моделей: сервер принимает неизвестный вариант и падает на ходе.
pub fn variants(models: &Value) -> HashMap<String, Vec<String>> {
    models
        .get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|model| Some((qualified(model)?, variants_of(model))))
        .collect()
}

/// Разбор шаблона фильтра: максимум одна `*` в начале и одна в конце.
/// `None` — звёздочка осталась в середине (`gpt*mini`, `**x`, `x**`).
pub fn pattern_parts(pattern: &str) -> Option<(bool, bool, &str)> {
    let (leading, rest) = match pattern.strip_prefix('*') {
        Some(rest) => (true, rest),
        None => (false, pattern),
    };
    let (trailing, core) = match rest.strip_suffix('*') {
        Some(core) => (true, core),
        None => (false, rest),
    };
    (!core.contains('*')).then_some((leading, trailing, core))
}

fn match_pattern(pattern: &str, id: &str) -> bool {
    match pattern_parts(pattern) {
        None => false,
        Some((true, true, core)) => id.contains(core),
        Some((true, false, core)) => id.ends_with(core),
        Some((false, true, core)) => id.starts_with(core),
        Some((false, false, core)) => id == core,
    }
}

fn usable(model: &Value) -> bool {
    model.get("enabled").and_then(Value::as_bool) != Some(false)
        && model.get("status").and_then(Value::as_str) != Some("deprecated")
}

// Провайдер в идентификаторе `provider/model`; модель тоже может содержать `/`.
fn provider_of(id: &str) -> &str {
    id.split_once('/').map_or(id, |(provider, _)| provider)
}

fn provider_suffix(provider: &str) -> String {
    match provider {
        GO_PROVIDER => " · Go".to_owned(),
        "opencode" => " · Zen".to_owned(),
        other => format!(" · {other}"),
    }
}

// Одинаковые названия разных провайдеров получают подпись провайдера.
fn disambiguate_titles(entries: &mut [ModelEntry]) {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for entry in entries.iter() {
        *counts.entry(entry.title.clone()).or_insert(0) += 1;
    }
    for entry in entries.iter_mut() {
        if counts.get(&entry.title).copied().unwrap_or(0) > 1 {
            entry
                .title
                .push_str(&provider_suffix(provider_of(&entry.id)));
        }
    }
}

/// Все годные модели ответа любых провайдеров, модель по умолчанию самого OpenCode первой.
pub fn available(models: &Value, default: Option<&Value>) -> Vec<ModelEntry> {
    let default = default.and_then(|reply| qualified(reply.get("data")?));
    let mut entries: Vec<ModelEntry> = models
        .get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|model| usable(model))
        .filter_map(|model| {
            let id = qualified(model)?;
            let title = model
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(&id)
                .to_owned();
            let mut efforts = variants_of(model);
            if efforts.is_empty() {
                efforts.push(NO_VARIANT.to_owned());
            }
            Some(ModelEntry {
                id,
                title,
                efforts,
                images: accepts_images(model),
                context_window: model.pointer("/limit/context").and_then(Value::as_u64),
                free: is_free(model),
            })
        })
        .collect();
    entries.sort_by_key(|entry| Some(&entry.id) != default.as_ref());
    entries
}

/// Записи каталога машины из доступных моделей, выбор по умолчанию первым.
pub fn select(available: &[ModelEntry], filter: &Filter) -> Vec<ModelEntry> {
    let mut entries: Vec<ModelEntry> = available
        .iter()
        .filter(|entry| filter.keeps(entry))
        .cloned()
        .collect();
    if let Some(model) = &filter.default_model {
        prefer(&mut entries, model);
    }
    disambiguate_titles(&mut entries);
    entries
}

/// Модель из настройки воркера идёт первой: форма сессии выбирает первую.
pub fn prefer(entries: &mut [ModelEntry], model: &str) {
    if entries.iter().any(|entry| entry.id == model) {
        entries.sort_by_key(|entry| entry.id != model);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entries(
        models: &Value,
        default: Option<&Value>,
        providers: &[String],
        provider_models: &BTreeMap<String, Vec<String>>,
    ) -> Vec<ModelEntry> {
        let filter = Filter {
            providers: providers.to_vec(),
            provider_models: provider_models.clone(),
            ..Filter::default()
        };
        select(&available(models, default), &filter)
    }

    fn model(provider: &str, id: &str) -> Value {
        json!({
            "id": id, "providerID": provider, "name": id,
            "settings": {"apiKey": "секрет", "baseURL": "https://secret.example"},
            "variants": [{"id": "low", "settings": {"reasoningEffort": "low"}}],
            "limit": {"context": 1000}, "enabled": true, "status": "active",
        })
    }

    #[test]
    fn key_never_leaves_the_reply() {
        let list = json!({"data": [model("opencode-go", "a")]});
        let shown = format!("{:?}", entries(&list, None, &[], &BTreeMap::new()));
        assert!(shown.contains("opencode-go/a"));
        assert!(!shown.contains("секрет"));
        assert!(!shown.contains("secret.example"));
    }

    #[test]
    fn disabled_and_deprecated_models_are_left_out() {
        let mut disabled = model("opencode-go", "off");
        disabled["enabled"] = false.into();
        let mut old = model("opencode-go", "old");
        old["status"] = "deprecated".into();
        let list = json!({"data": [disabled, old, model("opencode-go", "ok")]});
        let found = entries(&list, None, &[], &BTreeMap::new());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, "opencode-go/ok");
    }

    #[test]
    fn default_model_goes_first_and_the_rest_keep_their_order() {
        let list = json!({"data": [
            model("opencode-go", "a"), model("opencode-go", "b"), model("opencode-go", "c"),
        ]});
        let default = json!({"data": {"id": "b", "providerID": "opencode-go"}});
        let ids: Vec<String> = entries(&list, Some(&default), &[], &BTreeMap::new())
            .into_iter()
            .map(|entry| entry.id)
            .collect();
        assert_eq!(ids, ["opencode-go/b", "opencode-go/a", "opencode-go/c"]);
    }

    #[test]
    fn preferred_model_goes_first_and_an_unknown_one_changes_nothing() {
        let list = json!({"data": [model("opencode-go", "a"), model("opencode-go", "b")]});
        let mut found = entries(&list, None, &[], &BTreeMap::new());
        prefer(&mut found, "opencode-go/b");
        assert_eq!(found[0].id, "opencode-go/b");
        prefer(&mut found, "opencode-go/absent");
        assert_eq!(found[0].id, "opencode-go/b");
    }

    #[test]
    fn model_without_variants_has_one_effort() {
        let mut plain = model("opencode-go", "plain");
        plain["variants"] = json!([]);
        let found = entries(&json!({"data": [plain]}), None, &[], &BTreeMap::new());
        assert_eq!(found[0].efforts, [NO_VARIANT]);
    }

    #[test]
    fn pictures_and_the_context_window_are_per_model() {
        let mut vision = model("opencode-go", "vision");
        vision["capabilities"] = json!({"input": ["text", "image"]});
        let mut plain = model("opencode-go", "plain");
        plain["capabilities"] = json!({"input": ["text"]});
        let list = json!({"data": [vision, plain]});
        let found = entries(&list, None, &[], &BTreeMap::new());
        assert_eq!(found[0].images, Some(true));
        assert_eq!(found[0].context_window, Some(1000));
        assert_eq!(found[1].images, Some(false));
        let silent = entries(
            &json!({"data": [model("opencode-go", "old")]}),
            None,
            &[],
            &BTreeMap::new(),
        );
        assert_eq!(silent[0].images, None, "the reply says nothing");
        let support = image_support(&list);
        assert_eq!(support.get("opencode-go/vision"), Some(&true));
        assert_eq!(support.get("opencode-go/plain"), Some(&false));
        assert_eq!(support.get("opencode-go/unknown"), None);
    }

    fn costing(provider: &str, id: &str, cost: Value) -> Value {
        let mut m = model(provider, id);
        m["cost"] = cost;
        m
    }

    fn price(input: f64, output: f64) -> Value {
        json!({"input": input, "output": output, "cache": {"read": 0, "write": 0}})
    }

    #[test]
    fn free_is_what_the_prices_say_and_never_for_the_subscription() {
        let list = json!({"data": [
            costing("openrouter", "vendor/zero:free", json!([price(0.0, 0.0)])),
            costing("openrouter", "vendor/paid", json!([price(0.5, 1.5)])),
            costing("openrouter", "vendor/tier", json!([price(0.0, 0.0), price(0.0, 2.0)])),
            costing("openrouter", "vendor/empty", json!([])),
            costing("openrouter", "vendor/partial", json!([{"input": 0}])),
            model("openrouter", "vendor/silent"),
            costing("opencode-go", "included", json!([price(0.0, 0.0)])),
            costing("opencode-go", "savant-free", json!([price(0.0, 0.0)])),
            costing("opencode-go", "paid", json!([price(1.0, 1.0)])),
        ]});
        let found = entries(&list, None, &["openrouter".to_owned()], &BTreeMap::new());
        let free: Vec<(&str, Option<bool>)> = found
            .iter()
            .map(|entry| (entry.id.as_str(), entry.free))
            .collect();
        assert_eq!(
            free,
            [
                ("openrouter/vendor/zero:free", Some(true)),
                ("openrouter/vendor/paid", Some(false)),
                ("openrouter/vendor/tier", Some(false)),
                ("openrouter/vendor/empty", None),
                ("openrouter/vendor/partial", None),
                ("openrouter/vendor/silent", None),
                ("opencode-go/included", None),
                ("opencode-go/savant-free", Some(true)),
                ("opencode-go/paid", None),
            ]
        );
    }

    #[test]
    fn id_with_a_slash_stays_whole() {
        let list = json!({"data": [model("openrouter", "anthropic/fable")]});
        let found = entries(&list, None, &["openrouter".to_owned()], &BTreeMap::new());
        assert_eq!(found[0].id, "openrouter/anthropic/fable");
    }

    fn filters(entries: &[(&str, &[&str])]) -> BTreeMap<String, Vec<String>> {
        entries
            .iter()
            .map(|(provider, patterns)| {
                (
                    (*provider).to_owned(),
                    patterns
                        .iter()
                        .map(|pattern| (*pattern).to_owned())
                        .collect(),
                )
            })
            .collect()
    }

    fn ids(found: Vec<ModelEntry>) -> Vec<String> {
        found.into_iter().map(|entry| entry.id).collect()
    }

    fn titles(found: Vec<ModelEntry>) -> Vec<String> {
        found.into_iter().map(|entry| entry.title).collect()
    }

    fn named(provider: &str, id: &str, name: &str) -> Value {
        let mut m = model(provider, id);
        m["name"] = name.into();
        m
    }

    fn unnamed(provider: &str, id: &str) -> Value {
        let mut m = model(provider, id);
        m.as_object_mut().unwrap().remove("name");
        m
    }

    #[test]
    fn duplicate_title_gets_provider_suffix() {
        let list = json!({"data": [
            named("opencode", "flash", "Hy4 flash Free"),
            named("opencode-go", "flash", "Hy4 flash Free"),
        ]});
        let providers = vec!["opencode".to_owned()];
        let found = entries(&list, None, &providers, &BTreeMap::new());
        assert_eq!(
            titles(found),
            ["Hy4 flash Free · Zen", "Hy4 flash Free · Go"]
        );
    }

    #[test]
    fn unique_title_stays_unchanged() {
        let list = json!({"data": [
            named("opencode", "flash", "Hy4 flash Free"),
            named("opencode-go", "pickle", "Big Pickle"),
        ]});
        let providers = vec!["opencode".to_owned()];
        let found = entries(&list, None, &providers, &BTreeMap::new());
        assert_eq!(titles(found), ["Hy4 flash Free", "Big Pickle"]);
    }

    #[test]
    fn other_provider_gets_its_id_as_suffix() {
        let list = json!({"data": [
            named("opencode", "flash", "Shared"),
            named("opencode-go", "flash", "Shared"),
            named("openrouter", "flash", "Shared"),
        ]});
        let providers = vec!["opencode".to_owned(), "openrouter".to_owned()];
        let found = entries(&list, None, &providers, &BTreeMap::new());
        assert_eq!(
            titles(found),
            ["Shared · Zen", "Shared · Go", "Shared · openrouter"]
        );
    }

    #[test]
    fn missing_names_fall_back_to_ids_without_colliding() {
        let list = json!({"data": [
            unnamed("opencode", "flash"),
            unnamed("opencode-go", "flash"),
        ]});
        let providers = vec!["opencode".to_owned()];
        let found = entries(&list, None, &providers, &BTreeMap::new());
        assert_eq!(titles(found), ["opencode/flash", "opencode-go/flash"]);
    }

    #[test]
    fn default_model_stays_first_after_titles_are_disambiguated() {
        let list = json!({"data": [
            named("opencode", "a", "Shared"),
            named("opencode-go", "b", "Shared"),
        ]});
        let providers = vec!["opencode".to_owned()];
        let default = json!({"data": {"id": "b", "providerID": "opencode-go"}});
        let found = entries(&list, Some(&default), &providers, &BTreeMap::new());
        assert_eq!(ids(found.clone()), ["opencode-go/b", "opencode/a"]);
        assert_eq!(titles(found), ["Shared · Go", "Shared · Zen"]);
    }

    #[test]
    fn provider_models_keep_only_matching_models() {
        let list = json!({"data": [
            model("opencode", "crouton-alpha-free"),
            model("opencode", "big-pickle"),
            model("opencode", "gpt-6.1-sol"),
        ]});
        let providers = vec!["opencode".to_owned()];
        let found = entries(
            &list,
            None,
            &providers,
            &filters(&[("opencode", &["*-free", "big-pickle"])]),
        );
        assert_eq!(
            ids(found),
            ["opencode/crouton-alpha-free", "opencode/big-pickle"]
        );
    }

    #[test]
    fn provider_without_an_entry_keeps_every_model() {
        let list = json!({"data": [
            model("opencode-go", "go-a"),
            model("opencode-go", "go-b"),
            model("opencode", "keep"),
        ]});
        let providers = vec!["opencode".to_owned()];
        let found = entries(
            &list,
            None,
            &providers,
            &filters(&[("opencode", &["keep"])]),
        );
        assert_eq!(
            ids(found),
            ["opencode-go/go-a", "opencode-go/go-b", "opencode/keep"]
        );
    }

    #[test]
    fn empty_provider_list_keeps_no_models_of_that_provider() {
        let list = json!({"data": [
            model("opencode-go", "go-a"),
            model("opencode", "a"),
        ]});
        let providers = vec!["opencode".to_owned()];
        let found = entries(&list, None, &providers, &filters(&[("opencode", &[])]));
        assert_eq!(ids(found), ["opencode-go/go-a"]);
    }

    #[test]
    fn go_provider_models_are_filtered_too() {
        let list = json!({"data": [
            model("opencode-go", "crouton-alpha-free"),
            model("opencode-go", "gpt-6.1-sol"),
        ]});
        let found = entries(&list, None, &[], &filters(&[("opencode-go", &["*-free"])]));
        assert_eq!(ids(found), ["opencode-go/crouton-alpha-free"]);
    }

    #[test]
    fn patterns_anchor_stars_at_the_ends() {
        assert!(match_pattern("gpt-*", "gpt-6.1-sol"));
        assert!(!match_pattern("gpt-*", "crouton-gpt-6.1"));
        assert!(match_pattern("*-free", "crouton-alpha-free"));
        assert!(!match_pattern("*-free", "free-alpha"));
        assert!(match_pattern("*flash*", "muse-flash-1"));
        assert!(!match_pattern("*flash*", "muse"));
        assert!(match_pattern("*", "anything/at/all"));
        assert!(match_pattern("big-pickle", "big-pickle"));
        assert!(!match_pattern("big-pickle", "big-pickle-2"));
    }

    #[test]
    fn only_leading_and_trailing_stars_are_patterns() {
        for pattern in ["gpt*mini", "**x", "x**", "a*b*c"] {
            assert!(pattern_parts(pattern).is_none(), "{pattern}");
        }
        for pattern in ["*", "*-free", "gpt-*", "*flash*", "exact"] {
            assert!(pattern_parts(pattern).is_some(), "{pattern}");
        }
    }

    #[test]
    fn slash_model_id_matches_the_whole_part_after_the_provider() {
        let list = json!({"data": [model("openrouter", "anthropic/fable")]});
        let providers = vec!["openrouter".to_owned()];
        let found = entries(
            &list,
            None,
            &providers,
            &filters(&[("openrouter", &["anthropic/*"])]),
        );
        assert_eq!(ids(found), ["openrouter/anthropic/fable"]);
    }

    #[test]
    fn default_model_filtered_out_stays_out() {
        let list = json!({"data": [
            model("opencode-go", "keep"),
            model("opencode-go", "default"),
        ]});
        let default = json!({"data": {"id": "default", "providerID": "opencode-go"}});
        let found = entries(
            &list,
            Some(&default),
            &[],
            &filters(&[("opencode-go", &["keep"])]),
        );
        assert_eq!(ids(found), ["opencode-go/keep"]);
    }

    fn filter(providers: &[&str]) -> Filter {
        Filter {
            providers: providers.iter().map(|name| (*name).to_owned()).collect(),
            ..Filter::default()
        }
    }

    #[test]
    fn only_free_keeps_go_and_only_free_models_of_other_providers() {
        let list = json!({"data": [
            costing("opencode-go", "go-included", json!([price(0.0, 0.0)])),
            named("opencode-go", "go-unpriced", "Unpriced"),
            costing("openrouter", "a-free", json!([price(0.0, 0.0)])),
            costing("openrouter", "b-paid", json!([price(1.0, 2.0)])),
        ]});
        let mut chosen = filter(&["openrouter"]);
        chosen.only_free = true;
        let found = select(&available(&list, None), &chosen);
        assert_eq!(
            ids(found),
            [
                "opencode-go/go-included",
                "opencode-go/go-unpriced",
                "openrouter/a-free"
            ]
        );
    }

    #[test]
    fn selection_puts_the_filter_default_first_and_labels_only_shown_twins() {
        let list = json!({"data": [
            named("opencode", "a", "Shared"),
            named("opencode-go", "b", "Shared"),
            named("opencode-go", "c", "Other"),
        ]});
        let all = available(&list, None);
        let mut chosen = filter(&["opencode"]);
        chosen.default_model = Some("opencode-go/c".to_owned());
        assert_eq!(
            titles(select(&all, &chosen)),
            ["Other", "Shared · Zen", "Shared · Go"]
        );
        // Без второго провайдера одинаковых названий в списке нет.
        assert_eq!(titles(select(&all, &filter(&[]))), ["Shared", "Other"]);
    }

    #[test]
    fn filter_check_is_the_one_of_the_config_file() {
        assert_eq!(filter(&["openrouter"]).check(), Ok(()));
        let mut inner = filter(&["openrouter"]);
        inner.provider_models = filters(&[("openrouter", &["gpt*mini"])]);
        assert_eq!(
            inner.check(),
            Err(("openrouter".to_owned(), Some("gpt*mini".to_owned())))
        );
        let mut unlisted = filter(&[]);
        unlisted.provider_models = filters(&[("openrouter", &["*:free"])]);
        assert_eq!(unlisted.check(), Err(("openrouter".to_owned(), None)));
        let mut go = filter(&[]);
        go.provider_models = filters(&[("opencode-go", &["*"])]);
        assert_eq!(go.check(), Ok(()));
    }
}
