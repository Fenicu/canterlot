//! Криптографический провайдер TLS процесса.
//!
//! Хаб, воркер и установщик берут один и тот же провайдер `aws-lc-rs`: только он
//! умеет ML-KEM, и с возможностью `prefer-post-quantum` группа `X25519MLKEM768`
//! идёт первой. Явная установка в начале процесса не даёт rustls выбирать провайдер
//! по включённым возможностям крейта и падать, если в дереве окажутся и `ring`,
//! и `aws-lc-rs`.

use std::sync::Once;

static INSTALL: Once = Once::new();

/// Ставит `aws-lc-rs` провайдером процесса. Вызов безопасен и идемпотентен:
/// поздний вызов не меняет уже выбранный провайдер.
pub fn install_crypto_provider() {
    INSTALL.call_once(|| {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}

/// Клиент `reqwest` с провайдером TLS процесса: без возможности `*-no-provider`
/// у reqwest нет своего провайдера, и без установленного он паникует.
pub fn client_builder() -> reqwest::ClientBuilder {
    install_crypto_provider();
    reqwest::Client::builder()
}
