//! Caddyfile одноразового образа web: три режима TLS из одного источника.

use std::path::Path;

use canterlot_ctl::{
    cli::AioTls,
    render::{aio_csp, render_aio_caddyfile},
};

const CSP_TXT: &str = "default-src 'self'; connect-src 'self' wss://chat.example.com\n";
// Схема и порт известны только в контейнере: весь источник WebSocket — одна переменная.
const AIO_CSP: &str = "default-src 'self'; connect-src 'self' {$CANTERLOT_WS_ORIGIN}";

fn golden(mode: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden/aio")
        .join(format!("Caddyfile.{mode}"));
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

#[test]
fn aio_caddyfile_off_matches_golden() {
    assert_eq!(
        render_aio_caddyfile(AioTls::Off, AIO_CSP),
        golden("off"),
        "off"
    );
}

#[test]
fn aio_caddyfile_acme_matches_golden() {
    assert_eq!(
        render_aio_caddyfile(AioTls::Acme, AIO_CSP),
        golden("acme"),
        "acme"
    );
}

#[test]
fn aio_caddyfile_internal_matches_golden() {
    assert_eq!(
        render_aio_caddyfile(AioTls::Internal, AIO_CSP),
        golden("internal"),
        "internal"
    );
}

#[test]
fn aio_csp_names_the_runtime_site() {
    assert_eq!(aio_csp(CSP_TXT).unwrap(), AIO_CSP);
    // Та же проверка, что у установщика: без образца и с кавычками CSP не принимается.
    assert!(aio_csp("default-src 'self'").is_err());
    assert!(aio_csp("x \"y\" wss://chat.example.com").is_err());
}

#[test]
fn aio_caddyfile_proxies_only_to_the_upstream_alias() {
    for mode in [AioTls::Off, AioTls::Acme, AioTls::Internal] {
        let text = render_aio_caddyfile(mode, AIO_CSP);
        assert!(
            text.contains("reverse_proxy hub-upstream:8080 {"),
            "{mode:?}: {text}"
        );
        // Путь через egress или прямое имя hub не должны появляться.
        assert!(!text.contains("hub:8080"), "{mode:?}: {text}");
    }
}

#[test]
fn aio_caddyfile_scrubs_headers_before_proxy() {
    for mode in [AioTls::Off, AioTls::Acme, AioTls::Internal] {
        let text = render_aio_caddyfile(mode, AIO_CSP);
        let proxy = text
            .find("reverse_proxy")
            .unwrap_or_else(|| panic!("{mode:?}: no proxy"));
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
            let at = text
                .find(scrub)
                .unwrap_or_else(|| panic!("{mode:?}: missing {scrub}"));
            assert!(at > last && at < proxy, "{mode:?}: {scrub} out of order");
            last = at;
        }
        // Хаб в compose пишет `secret` в том proxy-secret, смонтированный в
        // /run/secrets/proxy: с другим путём Caddy шлёт пустой секрет, и хаб отвергает всё.
        assert!(
            text.contains("header_up X-Canterlot-Proxy {file./run/secrets/proxy/secret}"),
            "{mode:?}: {text}"
        );
        assert!(text.contains("header_up X-Canterlot-Client-Ip {remote_host}"));
    }
}
