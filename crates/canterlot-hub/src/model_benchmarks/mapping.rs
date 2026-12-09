//! Сопоставление идентификатора модели каталога со слагом Artificial Analysis.
//! Чистая функция: список слагов приходит снаружи, поэтому её легко проверить таблицей.

/// Известные исключения: после обычных правил слаг заменяется здесь.
const OVERRIDES: &[(&str, &str)] = &[("muse-spark-open", "muse-spark")];

/// Суффиксы каталога, которых нет в слагах Artificial Analysis.
const STRIPPED_SUFFIXES: &[&str] = &["-free", "-contributor"];

/// Суффиксы усилия в порядке предпочтения, когда базового слага нет.
const EFFORT_SUFFIXES: &[&str] = &["-high", "-medium", "-non-reasoning"];

/// Слаг Artificial Analysis для модели каталога.
///
/// `resolved` — конкретная модель, в которую псевдоним разрешился на машине
/// (например, `claude-opus-5-5` для `opus[1m]`); без неё псевдоним Claude
/// берёт самую новую базовую модель семейства.
pub fn aa_slug(model: &str, resolved: Option<&str>, slugs: &[&str]) -> Option<String> {
    let normalized = normalize(model);
    if normalized.is_empty() {
        return None;
    }
    let normalized = alias(&normalized, resolved, slugs).unwrap_or(normalized);
    if let Some((_, target)) = OVERRIDES.iter().find(|(from, _)| *from == normalized) {
        return slugs.contains(target).then(|| (*target).to_owned());
    }
    if slugs.contains(&normalized.as_str()) {
        return Some(normalized);
    }
    for suffix in EFFORT_SUFFIXES {
        let candidate = format!("{normalized}{suffix}");
        if slugs.contains(&candidate.as_str()) {
            return Some(candidate);
        }
    }
    let mut prefixed: Vec<&str> = slugs
        .iter()
        .copied()
        .filter(|slug| slug.starts_with(&format!("{normalized}-")))
        .collect();
    // «Любой» из правил, но один и тот же при каждом запуске: порядок слагов
    // приходит из выборки и не должен решать выбор.
    prefixed.sort_unstable();
    if let Some(slug) = prefixed.first() {
        return Some((*slug).to_owned());
    }
    // Вендор в слаге, а в каталоге его нет (`hy4-flash` → `tencent-hy4-flash`):
    // только если такой слаг ровно один, иначе это была бы догадка между семьями.
    let suffix = format!("-{normalized}");
    let mut matches = slugs.iter().copied().filter(|slug| slug.ends_with(&suffix));
    let first = matches.next()?;
    matches.next().is_none().then(|| first.to_owned())
}

/// Нижний регистр, без префикса провайдера, точек и суффиксов каталога.
fn normalize(model: &str) -> String {
    let mut text = model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .to_ascii_lowercase()
        .replace('.', "-");
    'outer: loop {
        for suffix in STRIPPED_SUFFIXES {
            if let Some(rest) = text.strip_suffix(suffix) {
                text = rest.to_owned();
                continue 'outer;
            }
        }
        break;
    }
    text
}

/// Псевдоним Claude Code вида `opus[1m]`: конкретная модель или новейшая базовая
/// модель семейства.
fn alias(model: &str, resolved: Option<&str>, slugs: &[&str]) -> Option<String> {
    let family = model.strip_suffix("[1m]")?;
    if let Some(resolved) = resolved {
        let resolved = normalize(resolved);
        if !resolved.is_empty() {
            return Some(resolved);
        }
    }
    let prefix = format!("claude-{family}-");
    slugs
        .iter()
        .copied()
        .filter(|slug| slug.starts_with(&prefix) && !has_effort_suffix(slug))
        .max_by(|a, b| version(a).cmp(&version(b)))
        .map(str::to_owned)
}

fn has_effort_suffix(slug: &str) -> bool {
    [
        "-high",
        "-medium",
        "-low",
        "-xhigh",
        "-non-reasoning",
        "-adaptive",
        "-thinking",
    ]
    .iter()
    .any(|suffix| slug.ends_with(suffix))
}

/// Номер версии для сравнения: числовые части по порядку, недостающая часть — ноль.
fn version(slug: &str) -> Vec<u64> {
    slug.split('-')
        .filter_map(|part| part.parse::<u64>().ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::aa_slug;

    // Выдуманный список в форме настоящего: значения проверяют правила, а не данные.
    const SLUGS: &[&str] = &[
        "claude-fable-5-1",
        "claude-fable-5-1-high",
        "claude-fable-5-2",
        "claude-opus-5-5",
        "claude-opus-5-5-high",
        "claude-opus-5-5-medium",
        "claude-sonnet-5-5",
        "claude-sonnet-5-5-high",
        "deepseek-v4-1-flash",
        "deepseek-v4-1-flash-non-reasoning",
        "gpt-6-1-sol",
        "gpt-6-1-sol-high",
        "muse-spark",
        "muse-spark-1-3",
        "muse-spark-open",
        "tencent-hy4",
        "tencent-hy4-flash",
        "vendor-flash-one",
        "vendor-flash-two",
    ];

    fn slug(model: &str) -> Option<&'static str> {
        let found = aa_slug(model, None, SLUGS)?;
        SLUGS.iter().copied().find(|item| *item == found)
    }

    #[test]
    fn strips_provider_prefix_and_catalog_suffixes() {
        assert_eq!(
            slug("opencode-go/deepseek-v4.1-flash-free"),
            Some("deepseek-v4-1-flash")
        );
        assert_eq!(
            slug("opencode/muse-spark-1.3-contributor"),
            Some("muse-spark-1-3")
        );
        assert_eq!(
            slug("opencode/opencode-go/gpt-6.1-sol"),
            Some("gpt-6-1-sol")
        );
    }

    #[test]
    fn replaces_dots_with_dashes() {
        assert_eq!(slug("opencode-go/kimi-k3.1-pro"), None);
        assert_eq!(
            slug("opencode-go/deepseek-v4.1-flash"),
            Some("deepseek-v4-1-flash")
        );
    }

    #[test]
    fn claude_alias_uses_the_resolved_model() {
        assert_eq!(
            aa_slug("opus[1m]", Some("claude-opus-5-5"), SLUGS).as_deref(),
            Some("claude-opus-5-5")
        );
        assert_eq!(
            aa_slug("sonnet[1m]", Some("anthropic/claude-sonnet-5-5"), SLUGS).as_deref(),
            Some("claude-sonnet-5-5")
        );
    }

    #[test]
    fn claude_alias_without_resolution_takes_the_newest_base_model() {
        assert_eq!(slug("fable[1m]"), Some("claude-fable-5-2"));
        assert_eq!(slug("opus[1m]"), Some("claude-opus-5-5"));
    }

    #[test]
    fn prefers_the_base_slug_then_effort_suffixes() {
        assert_eq!(slug("gpt-6.1-sol"), Some("gpt-6-1-sol"));
        assert_eq!(slug("gpt-6.1-sol-free"), Some("gpt-6-1-sol"));
        // Базового слага нет: сначала -high, потом -medium, потом любой.
        let only_effort: &[&str] = &["model-x-medium", "model-x-high"];
        assert_eq!(
            aa_slug("model-x", None, only_effort).as_deref(),
            Some("model-x-high")
        );
        let only_medium: &[&str] = &["model-x-medium", "model-x-low"];
        assert_eq!(
            aa_slug("model-x", None, only_medium).as_deref(),
            Some("model-x-medium")
        );
        let other: &[&str] = &["model-x-preview", "model-x-low"];
        assert_eq!(
            aa_slug("model-x", None, other).as_deref(),
            Some("model-x-low")
        );
    }

    #[test]
    fn takes_a_unique_vendor_prefixed_match() {
        assert_eq!(slug("hy4-flash"), Some("tencent-hy4-flash"));
        assert_eq!(slug("hy4"), Some("tencent-hy4"));
    }

    #[test]
    fn ambiguous_vendor_match_gets_no_data() {
        assert_eq!(slug("flash"), None);
    }

    #[test]
    fn unknown_model_gets_no_data() {
        assert_eq!(slug("space-bunny"), None);
        assert_eq!(aa_slug("", None, SLUGS), None);
    }

    #[test]
    fn override_table_handles_known_exceptions() {
        assert_eq!(slug("muse-spark-open"), Some("muse-spark"));
    }
}
