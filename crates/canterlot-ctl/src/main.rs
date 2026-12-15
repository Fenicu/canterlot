// Ошибки busy и unfinished несут запись операции: этот состав зафиксирован контрактом.
#![allow(clippy::result_large_err)]

use std::path::PathBuf;

use canterlot_ctl::{
    adopt,
    cli::{Cli, Command, TlsCommand, UpdaterCommand},
    error::CtlError,
    hub_update::{HostRoute, host_route, update},
    install::{Host, install},
    join::join,
    layout::Layout,
    ops::OpResult,
    release::ReleaseSource,
    runner::SystemRunner,
    status::status,
    tls::add_name,
    uninstall::uninstall,
    updater::{self, Config, helper::HelperConfig},
    worker::WorkerHost,
    worker_update::update_worker,
};
use clap::Parser;

/// Итог печатает внутренний процесс в юните: внешний уже пересылает его stdout,
/// поэтому повторное сообщение снаружи давало бы строку дважды.
fn print_finished_here(in_unit: bool, result: &OpResult) -> bool {
    in_unit && matches!(result, OpResult::Done)
}

/// Сообщение о неуспешном обновлении печатает внутренний процесс: внешний уже пересылает
/// его вывод, и повторная строка снаружи давала бы одну и ту же ошибку дважды.
fn worker_update_failure(in_unit: bool, result: &OpResult) -> Option<String> {
    in_unit.then(|| format!("worker update: {result}"))
}

/// Пути воркера — от домашнего каталога того, кто запустил утилиту.
fn user_layout() -> Layout {
    Layout::new(
        PathBuf::from("/"),
        std::env::var_os("HOME").map(PathBuf::from),
    )
}

fn main() {
    canterlot_ctl::tls::install_crypto_provider();
    let cli = Cli::parse();
    match run(cli) {
        Ok(true) => {}
        // Операция завершилась, но не успехом (отказ, откат, ручные шаги): отчёт уже напечатан.
        Ok(false) => std::process::exit(1),
        Err(error) => {
            eprintln!("error: {error}");
            std::process::exit(1);
        }
    }
}

#[tokio::main]
async fn run(cli: Cli) -> Result<bool, CtlError> {
    // Корень — настоящий `/`; домашний каталог воркера установка узнаёт сама (getent).
    let layout = Layout::new(PathBuf::from("/"), None);
    let runner = SystemRunner;
    match cli.command() {
        Command::Install(args) => {
            let report = install(
                args,
                &layout,
                &runner,
                &ReleaseSource::default(),
                &Host::from_env(),
            )
            .await?;
            print!("{report}");
            Ok(true)
        }
        Command::Status(args) => {
            let home = std::env::var_os("HOME").map(PathBuf::from);
            // Обычный пользователь видит свой воркер; root — то, что записано в install.toml.
            let layout = if rustix::process::geteuid().is_root() {
                layout
            } else {
                Layout::new(PathBuf::from("/"), home)
            };
            let report = status(&layout, &runner).await?;
            if args.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{report}");
            }
            Ok(true)
        }
        Command::Join(args) => {
            let report = join(
                &args,
                &user_layout(),
                &runner,
                &ReleaseSource::default(),
                &WorkerHost::from_env(),
            )
            .await?;
            print!("{report}");
            Ok(true)
        }
        Command::Adopt(args) => {
            let report = adopt::adopt(
                &args,
                &layout,
                &runner,
                &ReleaseSource::default(),
                &Host::from_env(),
            )
            .await?;
            let ok = report.succeeded();
            print!("{report}");
            Ok(ok)
        }
        Command::Update(args) => {
            // Обычный пользователь обновляет свой воркер, sudo — весь хост хаба.
            let worker_layout = user_layout();
            match host_route(
                &layout,
                &worker_layout,
                rustix::process::geteuid().is_root(),
            ) {
                HostRoute::Hub => {
                    // Сначала хаб, затем воркер этого хоста от его учётной записи.
                    let reports = update(
                        args,
                        &layout,
                        &runner,
                        &ReleaseSource::default(),
                        &Host::from_env(),
                    )
                    .await?;
                    for report in &reports {
                        print!("{report}");
                    }
                    Ok(reports.iter().all(|r| r.succeeded()))
                }
                HostRoute::Worker => {
                    let host = WorkerHost::from_env();
                    let result = update_worker(
                        &args,
                        &worker_layout,
                        &runner,
                        &ReleaseSource::default(),
                        &host,
                    )
                    .await?;
                    match result {
                        OpResult::Done => {
                            if print_finished_here(host.in_unit, &result) {
                                println!("worker update finished");
                            }
                            Ok(true)
                        }
                        other => {
                            if let Some(message) = worker_update_failure(host.in_unit, &other) {
                                eprintln!("error: {message}");
                            }
                            Ok(false)
                        }
                    }
                }
                HostRoute::NeedsRoot => Err(CtlError::RootRequired("update".into())),
            }
        }
        Command::Uninstall(args) => {
            let report = uninstall(&args, &user_layout(), &runner, &WorkerHost::from_env()).await?;
            let ok = report.succeeded();
            print!("{report}");
            Ok(ok)
        }
        Command::Updater(UpdaterCommand::Serve(args)) => {
            let mut config = Config::from_env()?;
            if let Some(state) = args.state {
                config.state = state;
            }
            if let Some(install) = args.install {
                config.install = install;
            }
            if let Some(run_dir) = args.run_dir {
                config.run_dir = run_dir;
            }
            updater::serve::run(config).await?;
            Ok(true)
        }
        Command::Updater(UpdaterCommand::Helper(args)) => {
            if args.schema != updater::SCHEMA {
                eprintln!(
                    "error: unsupported helper schema {} (this binary speaks {})",
                    args.schema,
                    updater::SCHEMA
                );
                return Ok(false);
            }
            let config = HelperConfig {
                run: args.run,
                state: args.state,
                project: args.project,
                workdir: args.workdir,
                config_files: args.config_files,
                env_file: args.env_file,
                docker: canterlot_ctl::updater::docker::Docker::from_path(),
                home: std::env::var_os("HOME").map(PathBuf::from),
                up_timeout: std::time::Duration::from_secs(30 * 60),
                health_timeout: std::time::Duration::from_secs(5 * 60),
                pull_timeout: std::time::Duration::from_secs(30 * 60),
            };
            let record = updater::helper::run(config).await?;
            Ok(matches!(
                record.state,
                updater::record::State::Done | updater::record::State::Restored
            ))
        }
        Command::Tls(TlsCommand::AddName { name }) => {
            add_name(&name, &layout, &runner, &Host::from_env()).await?;
            println!("The hub certificate now also names {name}; the hub was restarted.");
            Ok(true)
        }
        Command::HostAgent => Err(CtlError::NotImplemented("host-agent")),
        Command::AioCaddyfile(args) => {
            let csp_txt = std::fs::read_to_string(&args.csp_file)?;
            let csp = canterlot_ctl::render::aio_csp(&csp_txt)?;
            print!(
                "{}",
                canterlot_ctl::render::render_aio_caddyfile(args.mode, &csp)
            );
            Ok(true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finished_is_printed_once_by_the_inner_process() {
        assert!(print_finished_here(true, &OpResult::Done));
        assert!(!print_finished_here(false, &OpResult::Done));
        assert!(!print_finished_here(
            true,
            &OpResult::FailedBeforeChange {
                reason: "test".into()
            }
        ));
    }

    fn refused() -> OpResult {
        OpResult::FailedBeforeChange {
            reason: "hub_older_than_target: the hub runs 1.99.1".into(),
        }
    }

    #[test]
    fn outer_process_does_not_repeat_the_inner_failure() {
        assert_eq!(worker_update_failure(false, &refused()), None);
    }

    #[test]
    fn inner_process_prints_the_failure_in_plain_words() {
        let message = worker_update_failure(true, &refused()).unwrap();
        assert!(message.contains("hub_older_than_target"), "{message}");
        assert!(!message.contains("FailedBeforeChange"), "{message}");
        assert!(!message.contains("reason:"), "{message}");
    }

    #[test]
    fn inner_process_prints_needs_owner_steps_once() {
        let result = OpResult::NeedsOwner {
            steps: vec!["first action".into(), "second action".into()],
        };
        assert_eq!(worker_update_failure(false, &result), None);
        let message = worker_update_failure(true, &result).unwrap();
        assert_eq!(message.matches("first action").count(), 1, "{message}");
        assert_eq!(message.matches("second action").count(), 1, "{message}");
        assert!(message.contains("needs owner:"), "{message}");
        let report = canterlot_ctl::hub_update::UpdateReport::Worker {
            user: "worker".into(),
            status: 1,
            output: String::new(),
            errors: format!("error: worker update: {result}\n"),
        };
        let text = report.to_string();
        assert_eq!(text.matches("first action").count(), 1, "{text}");
        assert!(!text.contains("to retry"), "{text}");
        assert!(text.contains("do not blindly retry"), "{text}");
    }
}
