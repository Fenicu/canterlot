//! Коды запуска и выхода Pi: только то, что нужно адаптеру в фазе A.
//! Текст ошибок Pi остаётся в отказе ввода или в диагностике; наружу идут коды.

use super::install::PiInstallError;
use super::process::PiStartError;

pub fn start_code(error: &PiInstallError) -> &'static str {
    match error {
        PiInstallError::NotFound(_) => "cli_not_found",
        PiInstallError::BadPackage(_) => "cli_package_broken",
        PiInstallError::NodeMissing(_) => "node_not_found",
        PiInstallError::BelowMinimum(_) => "cli_too_old",
    }
}

pub fn process_start_code(error: &PiStartError) -> &'static str {
    match error {
        PiStartError::Io(_) | PiStartError::NoPid => "cli_launch_failed",
    }
}

/// Ранний выход процесса: только узнаваемые отказы загрузчика, без текста наружу.
pub fn exit_cause(stderr: &[u8]) -> Option<&'static str> {
    let text = String::from_utf8_lossy(stderr);
    if text.contains("ERR_MODULE_NOT_FOUND")
        || text.contains("Cannot find module")
        || text.contains("canterlot launcher:")
    {
        Some("pi_launcher_failed")
    } else {
        None
    }
}
