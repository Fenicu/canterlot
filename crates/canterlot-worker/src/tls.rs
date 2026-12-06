//! Криптографический провайдер TLS процесса.
//!
//! Клиент gRPC воркера строит конфигурацию из провайдера процесса, а `reqwest`
//! без возможности `*-no-provider` своего провайдера не имеет. Поэтому провайдер
//! `aws-lc-rs` ставится явно и один раз: с `prefer-post-quantum` он предлагает
//! `X25519MLKEM768` первой группой, а классические группы остаются запасными.

use std::sync::Once;

static INSTALL: Once = Once::new();

/// Ставит `aws-lc-rs` провайдером процесса. Вызов безопасен и идемпотентен:
/// поздний вызов не меняет уже выбранный провайдер.
pub fn install_crypto_provider() {
    INSTALL.call_once(|| {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}

/// Клиент `reqwest` с провайдером TLS процесса.
pub fn client_builder() -> reqwest::ClientBuilder {
    install_crypto_provider();
    reqwest::Client::builder()
}
