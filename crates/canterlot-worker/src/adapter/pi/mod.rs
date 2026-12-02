//! Pi: поиск установки, версия, встроенные файлы загрузчика и гейта.
//!
//! Адаптер появится в следующих задачах плана; здесь только то, что нужно для
//! запуска Pi через загрузчик canterlot.

pub mod agentdir;
pub mod assets;
pub mod install;
pub mod process;
pub mod rpc;
pub mod sessions;
pub mod version;

pub use assets::{PiAssets, launch_command, write_assets};
pub use install::{PiInstall, PiInstallError, owner_agent_dir, resolve};
