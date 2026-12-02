#![forbid(unsafe_code)]

//! Двойник `pi --mode rpc` для тестов: см. `adapter::pi::replay`.

#[tokio::main]
async fn main() -> std::process::ExitCode {
    canterlot_worker::adapter::pi::replay::main(std::env::args().skip(1).collect()).await
}
