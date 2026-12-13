use std::{
    net::IpAddr,
    path::{Path, PathBuf},
};

use canterlot_ctl::{
    cli::{TlsMode, Version},
    render::{
        HUB_CLOUD_KEY, check_public_roots_transition, csp_for_origin, hub_trust_policy,
        render_caddyfile, render_compose, render_compose_fenced, render_front_block,
        render_hub_toml, render_worker_toml, render_worker_unit,
    },
    state::{Components, InstallState},
    worker::{DetectedAgent, Harness, MachineIds},
};
use uuid::Uuid;

const CSP_TXT: &str = "default-src 'self'; connect-src 'self' wss://chat.example.com\n";

fn state(mode: TlsMode) -> InstallState {
    let (origin, endpoint, front, login) = match mode {
        TlsMode::Acme => (
            "https://canterlot.example.org",
            "canterlot.example.org:7443",
            None,
            "owner",
        ),
        TlsMode::External => (
            "https://chat.example.com",
            "hub.example.internal:7444",
            Some("192.0.2.20".parse::<IpAddr>().unwrap()),
            "admin",
        ),
        TlsMode::SelfSigned => ("https://192.0.2.10", "192.0.2.10:7443", None, "owner"),
    };
    InstallState {
        format: 1,
        components: Components::default(),
        tls: Some(mode),
        origin: Some(origin.into()),
        grpc_endpoint: Some(endpoint.into()),
        grpc_publish_ip: None,
        http_publish_ip: None,
        front_ip: front,
        owner_login: Some(login.into()),
        hub_names: Vec::new(),
        worker_user: None,
        worker_home: None,
        speech_socket: None,
        speech_gid: None,
        attachments_dir: None,
        geoip_dir: None,
        notify_token_file: None,
        notify_token_receipt: None,
        model_benchmarks_key_receipt: None,
        model_benchmarks_key_file: None,
        model_benchmarks_key_dir_created: false,
        cloud_key_file: None,
        cloud_key_receipt: None,
        cloud_key_dir_created: false,
        db_role_credential: None,
        manifest_dir: None,
        hub_uid: 980,
        hub_gid: 980,
        created_paths: Vec::new(),
        adopted_paths: Vec::new(),
    }
}

fn golden(mode: &str, file: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(mode)
        .join(file);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn check_mode(mode: TlsMode, dir: &str) {
    let s = state(mode);
    let v = Version::parse("1.2.3").unwrap();
    let csp = csp_for_origin(CSP_TXT, s.origin.as_deref().unwrap()).unwrap();
    assert_eq!(
        render_compose(&s, &v),
        golden(dir, "compose.yaml"),
        "{dir} compose"
    );
    assert_eq!(
        render_caddyfile(&s, &csp),
        golden(dir, "Caddyfile"),
        "{dir} Caddyfile"
    );
    // hub.toml пишется выпуску, хаб которого знает `[deployment]`.
    let hub = Version::parse("2.0.0").unwrap();
    assert_eq!(
        render_hub_toml(&s, &hub),
        golden(dir, "hub.toml"),
        "{dir} hub.toml"
    );
    // Хаб читает hub.toml как TOML: файл обязан разбираться.
    let _: toml::Table = toml::from_str(&render_hub_toml(&s, &hub)).unwrap();
}

// Хаб 1.69.0 и старше отвергает незнакомую таблицу, и `install --version` не прошёл бы.
#[test]
fn hub_toml_names_the_installer_only_for_hubs_that_know_the_table() {
    let s = state(TlsMode::Acme);
    let render = |version: &str| -> toml::Table {
        toml::from_str(&render_hub_toml(&s, &Version::parse(version).unwrap())).unwrap()
    };
    for version in ["1.9.9", "1.68.0", "1.69.0"] {
        assert!(!render(version).contains_key("deployment"), "{version}");
    }
    for version in ["1.69.1", "1.70.0", "1.100.0", "2.0.0"] {
        assert_eq!(
            render(version)["deployment"]["kind"].as_str(),
            Some("installer"),
            "{version}"
        );
    }
}

/// Публикация на адресах нативного хаба и кавычки у нестандартных путей: пробел в
/// пути не должен превратить его в два аргумента compose.
#[test]
fn ports_bind_the_native_address_and_mounts_are_quoted() {
    let mut s = state(TlsMode::External);
    s.attachments_dir = Some(PathBuf::from("/srv/attachments mug"));
    s.grpc_publish_ip = Some("192.0.2.10".parse().unwrap());
    s.http_publish_ip = Some("192.0.2.10".parse().unwrap());
    let text = render_compose(&s, &Version::parse("2.0.0").unwrap());
    assert!(
        text.contains("      - \"/srv/attachments mug:/srv/attachments mug\"\n"),
        "{text}"
    );
    assert!(
        text.contains("      - \"192.0.2.10:7444:7443\"\n"),
        "{text}"
    );
    assert!(text.contains("      - \"192.0.2.10:8080:80\"\n"), "{text}");
}

/// Каждое монтирование — один скаляр YAML: `:ro` внутри кавычек, иначе файл не разбирается.
#[test]
fn read_only_mounts_are_one_yaml_scalar() {
    let mut s = state(TlsMode::External);
    s.notify_token_file = Some(PathBuf::from("/srv/gotify.token"));
    s.speech_socket = Some("/run/canterlot-speech/speech.sock".into());
    s.attachments_dir = Some(PathBuf::from("/srv/with \"quote\" and $var"));
    let text = render_compose(&s, &Version::parse("2.0.0").unwrap());
    assert!(
        text.contains("      - \"/srv/gotify.token:/srv/gotify.token:ro\"\n"),
        "{text}"
    );
    assert!(
        text.contains("      - \"/run/canterlot-speech:/run/canterlot-speech:ro\"\n"),
        "{text}"
    );
    assert!(
        text.contains(
            "      - \"/srv/with \\\"quote\\\" and $$var:/srv/with \\\"quote\\\" and $$var\"\n"
        ),
        "{text}"
    );
    // Ни одна строка списка не оставляет текст после закрывающей кавычки.
    for line in text.lines().filter(|l| l.trim_start().starts_with("- \"")) {
        assert!(line.trim_end().ends_with('"'), "{line}");
    }
}

/// Диктовка в стеке: таблица, каталог сокета и группа контейнера.
#[test]
fn dictation_renders_only_with_a_native_socket_for_hubs_that_know_it() {
    let socket = Path::new("/run/canterlot-speech/speech.sock");
    let mut s = state(TlsMode::External);
    s.speech_socket = Some(socket.into());
    s.speech_gid = Some(980);
    let hub = Version::parse("2.0.0").unwrap();
    let text = render_hub_toml(&s, &hub);
    let table: toml::Table = toml::from_str(&text).unwrap();
    assert_eq!(table["dictation"]["enabled"].as_bool(), Some(true));
    assert_eq!(
        table["dictation"]["socket"].as_str(),
        Some("/run/canterlot-speech/speech.sock")
    );

    let compose = render_compose(&s, &hub);
    assert!(
        compose.contains("      - \"/run/canterlot-speech:/run/canterlot-speech:ro\"\n"),
        "{compose}"
    );
    // Группа сокета, не равная gid хаба, добавляется контейнеру: без неё 0660 недоступен.
    let mut other = s.clone();
    other.speech_gid = Some(44);
    let compose = render_compose(&other, &hub);
    assert!(
        compose.contains("    group_add:\n      - \"44\"\n"),
        "{compose}"
    );
    assert!(
        !render_compose(&s, &hub).contains("group_add"),
        "same gid needs no add"
    );

    // Без сокета таблицы нет, даже у нового хаба.
    let plain = render_hub_toml(&state(TlsMode::Acme), &hub);
    assert!(!plain.contains("[dictation]"), "{plain}");
    // Старый хаб отверг бы таблицу.
    for version in ["1.33.0", "1.9.9"] {
        let old = render_hub_toml(&s, &Version::parse(version).unwrap());
        assert!(!old.contains("[dictation]"), "{version}: {old}");
    }
    let newer = render_hub_toml(&s, &Version::parse("1.34.0").unwrap());
    assert!(newer.contains("[dictation]"), "{newer}");
}

/// Ключ облачных раннеров видит только `hub`; повторная отрисовка (установка, обновление,
/// файл ограждения) сохраняет это монтирование.
#[test]
fn cloud_key_mount_survives_regeneration_and_stays_on_the_hub() {
    let mut s = state(TlsMode::External);
    assert!(
        !render_compose(&s, &Version::parse("2.0.0").unwrap()).contains(HUB_CLOUD_KEY),
        "an installation without a native cloud key must not gain a mount"
    );
    s.cloud_key_file = Some(PathBuf::from("/etc/canterlot/cloud-key/key.json"));
    let mount = "      - \"/etc/canterlot/cloud-key/key.json:/etc/canterlot/cloud/key.json:ro\"\n";
    for version in ["2.0.0", "2.1.0"] {
        let text = render_compose(&s, &Version::parse(version).unwrap());
        assert_eq!(text.matches(mount).count(), 1, "{version}: {text}");
        let hub = text.find("  hub:\n").unwrap();
        let init = text.find("  hub-init:\n").unwrap();
        assert!(text[hub..init].contains(mount), "{version}: {text}");
        assert!(!text[init..].contains(mount), "{version}: {text}");
    }
    // Ограждение меняет только публикацию портов и перезапуск; базовое монтирование
    // остаётся, иначе проба нового хаба осталась бы без ключа.
    let fenced = render_compose_fenced();
    assert!(!fenced.contains(HUB_CLOUD_KEY), "{fenced}");
    assert!(render_compose(&s, &Version::parse("2.0.0").unwrap()).contains(mount));
}

#[test]
fn cloud_key_mount_is_quoted_and_read_only() {
    let mut s = state(TlsMode::External);
    s.cloud_key_file = Some(PathBuf::from("/srv/keys with space/$cloud.json"));
    let text = render_compose(&s, &Version::parse("2.0.0").unwrap());
    assert!(
        text.contains(
            "      - \"/srv/keys with space/$$cloud.json:/etc/canterlot/cloud/key.json:ro\"\n"
        ),
        "{text}"
    );
    for line in text.lines().filter(|l| l.trim_start().starts_with("- \"")) {
        assert!(line.trim_end().ends_with('"'), "{line}");
    }
}

#[test]
fn cloud_key_survives_state_serialization() {
    let mut s = state(TlsMode::External);
    s.cloud_key_file = Some(PathBuf::from("/etc/canterlot/cloud-key/key.json"));
    let text = toml::to_string(&s).unwrap();
    let back: InstallState = toml::from_str(&text).unwrap();
    assert_eq!(back.cloud_key_file, s.cloud_key_file);
}

#[test]
fn render_acme_matches_golden() {
    check_mode(TlsMode::Acme, "acme");
}

#[test]
fn render_external_matches_golden() {
    check_mode(TlsMode::External, "external");
}

#[test]
fn render_self_signed_matches_golden() {
    check_mode(TlsMode::SelfSigned, "self-signed");
}

/// Встроенные публичные корни TLS получает только служба `hub` и только цель 1.75.0
/// и новее: прежний хаб маркера не знает, а откат возвращает прежний compose.
#[test]
fn public_roots_marker_goes_only_to_a_supported_hub() {
    let s = state(TlsMode::Acme);
    for version in ["1.2.3", "1.74.9"] {
        let text = render_compose(&s, &Version::parse(version).unwrap());
        assert!(
            !text.contains("CANTERLOT_INSTALLER_TLS_ROOTS"),
            "{version}: {text}"
        );
    }
    let marker = "      CANTERLOT_INSTALLER_TLS_ROOTS: \"public-v1\"\n";
    for version in ["1.75.0", "1.75.1", "1.76.0", "2.0.0"] {
        let text = render_compose(&s, &Version::parse(version).unwrap());
        assert_eq!(text.matches(marker).count(), 1, "{version}: {text}");
        let hub = position(&text, "  hub:\n");
        let init = position(&text, "  hub-init:\n");
        assert!(text[hub..init].contains(marker), "{version}: {text}");
    }
    // Файл ограждения — добавка к базовому compose: маркера в нём нет.
    assert!(!render_compose_fenced().contains("CANTERLOT_INSTALLER_TLS_ROOTS"));
}

/// Явное доверие в прежнем compose останавливает переход на публичные корни: ошибка
/// называет переменные, но не значения и пути. Прежняя цель рендерится как раньше.
#[test]
fn explicit_trust_in_the_previous_compose_stops_the_public_roots_switch() {
    let hub = |environment: &str| {
        format!(
            "name: canterlot\nservices:\n  postgres:\n    environment:\n      A: b\n  hub:\n    image: debian:trixie-slim\n    environment:\n{environment}  hub-init:\n    image: debian:trixie-slim\n"
        )
    };
    let target = Version::parse("1.75.0").unwrap();
    let older = Version::parse("1.74.9").unwrap();
    for (environment, name) in [
        (
            "      SSL_CERT_FILE: /srv/private/ca.pem\n",
            "SSL_CERT_FILE",
        ),
        (
            "      SSL_CERT_DIR: \"/srv/private/certs\"\n",
            "SSL_CERT_DIR",
        ),
        ("      SSL_CERT_FILE:\n", "SSL_CERT_FILE"),
        ("      - SSL_CERT_DIR=/srv/private/certs\n", "SSL_CERT_DIR"),
    ] {
        let text = hub(environment);
        let err = check_public_roots_transition(&text, &target).unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("tls_trust_transition_conflict"),
            "{message}"
        );
        assert!(message.contains(name), "{message}");
        assert!(
            !message.contains("/srv/private"),
            "a path leaked: {message}"
        );
        assert!(
            check_public_roots_transition(&text, &older).is_ok(),
            "{name}: a legacy target does not switch the mode"
        );
    }
    // Отображение маркера — политика установщика; незнакомое значение и env_file — нет.
    for (environment, installer_default) in [
        ("      CANTERLOT_INSTALLER_TLS_ROOTS: \"public-v1\"\n", true),
        ("      CANTERLOT_INSTALLER_TLS_ROOTS: \"legacy\"\n", false),
        ("      CANTERLOT_INSTALLER_TLS_ROOTS:\n", false),
        ("      env_file: hub.env\n", false),
    ] {
        let text = hub(environment);
        assert_eq!(
            check_public_roots_transition(&text, &target).is_ok(),
            installer_default,
            "{environment}"
        );
        assert_eq!(
            hub_trust_policy(&text).is_installer_default(),
            installer_default,
            "{environment}"
        );
    }
    // Чужая служба не делает политику хаба явной.
    let other = "name: canterlot\nservices:\n  hub:\n    image: debian:trixie-slim\n  hub-init:\n    environment:\n      SSL_CERT_FILE: /srv/private/ca.pem\n";
    assert!(hub_trust_policy(other).is_installer_default());
    assert!(check_public_roots_transition(other, &target).is_ok());
}

fn position(text: &str, needle: &str) -> usize {
    text.find(needle)
        .unwrap_or_else(|| panic!("missing {needle:?} in:\n{text}"))
}

#[test]
fn caddyfile_sets_default_sni_for_ip_site_only() {
    let v4 = state(TlsMode::SelfSigned);
    let text = render_caddyfile(&v4, "default-src 'self'");
    assert!(
        text.starts_with("{\n    default_sni 192.0.2.10\n}\n\n192.0.2.10 {\n"),
        "{text}"
    );

    let mut v6 = state(TlsMode::SelfSigned);
    v6.origin = Some("https://[2001:db8::1]".into());
    v6.grpc_endpoint = Some("[2001:db8::1]:7443".into());
    let text = render_caddyfile(&v6, "default-src 'self'");
    assert!(text.contains("    default_sni 2001:db8::1\n"), "{text}");
    assert!(text.contains("[2001:db8::1] {\n"), "{text}");
    assert!(!text.contains("default_sni ["), "{text}");

    // Для имени default_sni не нужен: у клиента есть SNI, сертификат выбирается по нему.
    for mode in [TlsMode::Acme, TlsMode::External, TlsMode::SelfSigned] {
        let mut s = state(mode);
        s.origin = Some("https://chat.example.com".into());
        if mode == TlsMode::External {
            s.front_ip = Some("192.0.2.20".parse().unwrap());
        }
        let text = render_caddyfile(&s, "default-src 'self'");
        assert!(!text.contains("default_sni"), "{mode:?}: {text}");
    }
}

#[test]
fn caddyfile_scrubs_headers_before_proxy() {
    for mode in [TlsMode::Acme, TlsMode::External, TlsMode::SelfSigned] {
        let text = render_caddyfile(&state(mode), "default-src 'self'");
        let proxy = position(&text, "reverse_proxy");
        let mut last = 0;
        for scrub in [
            "request_header -Remote-*",
            "request_header -X-Forwarded-*",
            // Метку CSRF читают до очистки семейства и возвращают после неё.
            "vars canterlot_client \"{header.X-Canterlot-Client}\"",
            "request_header -X-Canterlot-*",
            "@pwa vars {vars.canterlot_client} 1",
            "request_header @pwa X-Canterlot-Client 1",
        ] {
            let at = position(&text, scrub);
            assert!(at > last && at < proxy, "{mode:?}: {scrub} out of order");
            last = at;
        }
        assert!(text.contains("header_up X-Canterlot-Proxy {file./run/secrets/canterlot-proxy}"));
    }
}

#[test]
fn caddyfile_external_trusts_only_front_ip() {
    let text = render_caddyfile(&state(TlsMode::External), "default-src 'self'");
    assert_eq!(text.matches("trusted_proxies").count(), 2);
    assert!(text.contains("trusted_proxies static 192.0.2.20/32\n"));
    assert!(!text.contains("private_ranges"));
    assert!(text.contains("header_up X-Canterlot-Client-Ip {client_ip}"));
    // Края берут адрес TCP-пира: там {client_ip} позволил бы подделать адрес.
    for mode in [TlsMode::Acme, TlsMode::SelfSigned] {
        let edge = render_caddyfile(&state(mode), "default-src 'self'");
        assert!(!edge.contains("trusted_proxies"), "{mode:?}");
        assert!(!edge.contains("{client_ip}"), "{mode:?}");
        assert!(edge.contains("header_up X-Canterlot-Client-Ip {remote_host}"));
    }
}

#[test]
fn external_refuses_peers_other_than_front() {
    let text = render_caddyfile(&state(TlsMode::External), "default-src 'self'");
    let site = position(&text, ":80 {");
    let matcher = position(&text, "@notfront not remote_ip 192.0.2.20/32");
    let route = position(&text, "route {");
    let abort = position(&text, "abort @notfront");
    let scrub = position(&text, "request_header -Remote-*");
    let maint = position(&text, "@maint {");
    let proxy = position(&text, "reverse_proxy");
    // Внутри route directive идут в порядке записи; снаружи Caddy поставил бы abort после route.
    assert!(site < matcher && matcher < route && route < abort);
    assert!(abort < scrub && abort < maint && abort < proxy);
    assert!(text.contains("trusted_proxies static 192.0.2.20/32\n"));
    for mode in [TlsMode::Acme, TlsMode::SelfSigned] {
        let edge = render_caddyfile(&state(mode), "default-src 'self'");
        assert!(!edge.contains("@notfront"), "{mode:?}");
        assert!(!edge.contains("abort"), "{mode:?}");
    }
}

#[test]
fn maintenance_matcher_precedes_api_proxy() {
    for mode in [TlsMode::Acme, TlsMode::External, TlsMode::SelfSigned] {
        let text = render_caddyfile(&state(mode), "default-src 'self'");
        let maint = position(&text, "handle @maint");
        let api = position(&text, "handle @api");
        assert!(maint < api, "{mode:?}");
        assert!(text.contains("try_files /maintenance"));
        assert!(text.contains("respond `{\"error\":\"maintenance\"}` 503"));
    }
}

#[test]
fn csp_substitutes_origin_host() {
    assert_eq!(
        csp_for_origin(CSP_TXT, "https://pwa.example.org").unwrap(),
        "default-src 'self'; connect-src 'self' wss://pwa.example.org"
    );
    assert!(csp_for_origin("default-src 'self'", "https://pwa.example.org").is_err());
    assert!(csp_for_origin("x \"y\" wss://chat.example.com", "https://pwa.example.org").is_err());
}

#[test]
fn csp_substitutes_origin_host_with_explicit_port() {
    assert_eq!(
        csp_for_origin(CSP_TXT, "https://pwa.example.org:8443").unwrap(),
        "default-src 'self'; connect-src 'self' wss://pwa.example.org:8443"
    );
    // Явный порт по умолчанию Url::port() не возвращает: источник остаётся без порта.
    for origin in ["https://pwa.example.org", "https://pwa.example.org:443"] {
        assert_eq!(
            csp_for_origin(CSP_TXT, origin).unwrap(),
            "default-src 'self'; connect-src 'self' wss://pwa.example.org",
            "{origin}"
        );
    }
    assert_eq!(
        csp_for_origin(CSP_TXT, "https://[2001:db8::1]:8443").unwrap(),
        "default-src 'self'; connect-src 'self' wss://[2001:db8::1]:8443"
    );
}

#[test]
fn fenced_override_resets_hub_ports_and_disables_restart() {
    let text = render_compose_fenced();
    // Кандидат не должен перезапускаться Docker после упавшей миграции: иначе причина
    // отказа теряется среди бесконечных перезапусков.
    assert!(text.contains("  hub:\n    ports: !reset []\n    restart: \"no\"\n"));
}

#[test]
fn worker_toml_parses_and_restricts_roots_to_home() {
    let ids = MachineIds {
        machine_id: Uuid::nil(),
        installation_id: Uuid::nil(),
        restore_generation: Uuid::nil(),
    };
    let agents = [DetectedAgent {
        harness: Harness::ClaudeCode,
        executable: "/srv/home/.local/bin/claude".into(),
    }];
    let text = render_worker_toml(
        "https://localhost:7443",
        &ids,
        Path::new("/srv/home"),
        &agents,
    );
    let table: toml::Table = toml::from_str(&text).unwrap();
    assert_eq!(table["hub_url"].as_str(), Some("https://localhost:7443"));
    assert_eq!(
        table["token_file"].as_str(),
        Some("/srv/home/.config/canterlot/token")
    );
    assert_eq!(
        table["execution"]["allowed_workdir_roots"]
            .as_array()
            .unwrap()[0]
            .as_str(),
        Some("/srv/home")
    );
    assert_eq!(
        table["claude_code"]["executable"].as_str(),
        Some("/srv/home/.local/bin/claude")
    );
    assert!(!table.contains_key("codex"));
}

#[test]
fn worker_unit_runs_current_release() {
    let unit = render_worker_unit();
    assert!(unit.contains(
        "ExecStart=%h/.local/opt/canterlot/current/bin/canterlot-worker run --config %h/.config/canterlot/worker.toml\n"
    ));
    assert!(unit.contains("KillMode=process\n"));
    assert!(
        unit.contains("Delegate=memory pids\n"),
        "the worker owns the memory and pids controllers of its own unit"
    );
    assert!(
        unit.contains("DelegateSubgroup=control\n"),
        "systemd starts the main process in <unit>/control, not in the unit cgroup"
    );
    assert!(
        unit.contains("OOMPolicy=continue\n"),
        "a kill inside agents must not stop the service"
    );
    assert!(
        !unit.contains("Delegate=yes\n"),
        "Delegate=yes also enables cpu for every app.slice unit"
    );
    assert!(unit.contains("Type=notify\n"));
    assert!(
        unit.contains("WatchdogSec=180\n"),
        "overload must not kill the service; a real hang still does"
    );
}

#[test]
fn front_block_overwrites_forwarding_headers() {
    let text = render_front_block(
        &state(TlsMode::External),
        "192.0.2.10:8080".parse().unwrap(),
    );
    assert!(text.starts_with("chat.example.com {\n"));
    assert!(text.contains("reverse_proxy 192.0.2.10:8080"));
    assert!(text.contains("header_up X-Forwarded-For {remote_host}"));
}
