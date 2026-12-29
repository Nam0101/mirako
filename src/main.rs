use anyhow::Result;
use clap::{Parser, Subcommand};
use mirako::config::{self, Config};
use mirako::{client, server, setup, shim};
use std::path::PathBuf;

/// Remote builds: sync the project to another machine over ssh, run the command there, pull the outputs back.
///
/// `mirako ./gradlew assembleDebug` is the same as `mirako run -- ./gradlew assembleDebug`.
#[derive(Parser)]
#[command(name = "mirako", version, about, allow_external_subcommands = true)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// push → run COMMAND on the remote → pull
    Run {
        #[arg(long, short)]
        project: Option<PathBuf>,
        #[arg(long)]
        host: Option<String>,
        /// skip the upload
        #[arg(long)]
        no_push: bool,
        /// skip the download
        #[arg(long)]
        no_pull: bool,
        #[arg(long, short)]
        quiet: bool,
        /// COMMAND is a Gradle build whose tests go to the IDE that started it (passed by the Gradle shim)
        #[arg(long)]
        test_events: bool,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        command: Vec<String>,
    },
    /// upload the project (sources) to the remote
    Push {
        #[arg(long, short)]
        project: Option<PathBuf>,
        #[arg(long)]
        host: Option<String>,
    },
    /// download the build outputs from the remote
    Pull {
        #[arg(long, short)]
        project: Option<PathBuf>,
        #[arg(long)]
        host: Option<String>,
    },
    /// handshake with the remote agent (exit 0 when usable)
    Check {
        #[arg(long, short)]
        project: Option<PathBuf>,
        #[arg(long)]
        host: Option<String>,
        /// fail too when `idle_minutes` keeps a build on this machine (passed by the Gradle shim)
        #[arg(long)]
        for_build: bool,
    },
    /// copy this binary to the remote (`remote_bin`, default ~/.local/bin/mirako)
    RemoteInstall {
        #[arg(long, short)]
        project: Option<PathBuf>,
        #[arg(long)]
        host: Option<String>,
    },
    /// first run: global config, password-less ssh, what the host has, Gradle init script, agent on the host
    Setup {
        /// ssh host or alias; required the first time (written into the global config)
        #[arg(long)]
        host: Option<String>,
    },
    /// write sample config files (global and/or per-project)
    Init {
        /// write <project>/mirako.toml
        #[arg(long, short)]
        project: Option<PathBuf>,
        /// write ~/.config/mirako/config.toml
        #[arg(long)]
        global: bool,
    },
    /// remove project copies unused for `gc_days` on the remote, list the rest
    Gc {
        #[arg(long, short)]
        project: Option<PathBuf>,
        #[arg(long)]
        host: Option<String>,
        /// remove copies not synced for more than this many days (0: every one); default `gc_days`
        #[arg(long)]
        days: Option<u32>,
        /// list only
        #[arg(long)]
        dry_run: bool,
    },
    /// the Gradle init script for Android Studio / ./gradlew
    GradleShim {
        #[command(subcommand)]
        what: ShimCmd,
    },
    /// the agent started over ssh by the client (not for humans)
    Serve,
    #[command(external_subcommand)]
    External(Vec<String>),
}

#[derive(Subcommand)]
enum ShimCmd {
    /// write ~/.gradle/init.d/mirako.gradle pointing at this binary
    Install,
    /// print the init script
    Print,
}

fn main() {
    let code = match real_main() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("mirako: {e:#}");
            2
        }
    };
    std::process::exit(code);
}

fn load(project: Option<&PathBuf>, host: Option<&str>) -> Result<(PathBuf, Config)> {
    let root = client::project_root_for(project)?;
    let cfg = Config::load(&root, host)?;
    Ok((root, cfg))
}

fn real_main() -> Result<i32> {
    let cli = Cli::parse();
    match cli.cmd {
        None => {
            use clap::CommandFactory;
            Cli::command().print_help()?;
            Ok(2)
        }
        Some(Cmd::Serve) => {
            server::serve()?;
            Ok(0)
        }
        Some(Cmd::External(command)) => {
            let (root, cfg) = load(None, None)?;
            client::run(
                &root,
                &cfg,
                &command,
                &client::RunOptions {
                    push: true,
                    pull: true,
                    quiet: false,
                },
            )
        }
        Some(Cmd::Run {
            project,
            host,
            no_push,
            no_pull,
            quiet,
            test_events,
            mut command,
        }) => {
            let (root, mut cfg) = load(project.as_ref(), host.as_deref())?;
            if test_events {
                // the init script that reports the tests goes up with the project, out of the excluded `.gradle`
                command.extend(shim::test_events(&root)?);
                cfg.exclude_local.push(format!("!/{}", shim::TEST_EVENTS));
            }
            client::run(
                &root,
                &cfg,
                &command,
                &client::RunOptions {
                    push: !no_push,
                    pull: !no_pull,
                    quiet,
                },
            )
        }
        Some(Cmd::Push { project, host }) => {
            let (root, cfg) = load(project.as_ref(), host.as_deref())?;
            client::run(
                &root,
                &cfg,
                &[],
                &client::RunOptions {
                    push: true,
                    pull: false,
                    quiet: false,
                },
            )
        }
        Some(Cmd::Pull { project, host }) => {
            let (root, cfg) = load(project.as_ref(), host.as_deref())?;
            client::run(
                &root,
                &cfg,
                &[],
                &client::RunOptions {
                    push: false,
                    pull: true,
                    quiet: false,
                },
            )
        }
        Some(Cmd::Check { project, host, for_build }) => {
            let (_root, cfg) = load(project.as_ref(), host.as_deref())?;
            client::check(&cfg, for_build)?;
            Ok(0)
        }
        Some(Cmd::RemoteInstall { project, host }) => {
            let (_root, cfg) = load(project.as_ref(), host.as_deref())?;
            client::remote_install(&cfg)?;
            Ok(0)
        }
        Some(Cmd::Setup { host }) => {
            setup::setup(host.as_deref())?;
            Ok(0)
        }
        Some(Cmd::Init { project, global }) => {
            if global {
                let p = config::global_config_path();
                if p.exists() {
                    println!("{} already exists", p.display());
                } else {
                    std::fs::create_dir_all(p.parent().unwrap())?;
                    std::fs::write(&p, config::SAMPLE_GLOBAL_TOML)?;
                    println!("wrote {}", p.display());
                }
            }
            if project.is_some() || !global {
                let root = client::project_root_for(project.as_ref())?;
                let p = root.join("mirako.toml");
                if p.exists() {
                    println!("{} already exists", p.display());
                } else {
                    std::fs::write(&p, config::SAMPLE_PROJECT_TOML)?;
                    println!("wrote {}", p.display());
                }
            }
            Ok(0)
        }
        Some(Cmd::Gc {
            project,
            host,
            days,
            dry_run,
        }) => {
            // works outside a project too: the global config alone names the host
            let root = client::project_root_for(project.as_ref()).unwrap_or_else(|_| PathBuf::from("."));
            let cfg = Config::load(&root, host.as_deref())?;
            client::gc(&cfg, days, dry_run)?;
            Ok(0)
        }
        Some(Cmd::GradleShim { what }) => {
            match what {
                ShimCmd::Install => println!("wrote {}", shim::install()?.display()),
                ShimCmd::Print => print!("{}", shim::init_script(&shim::this_binary()?, config::shim_check()?)),
            }
            Ok(0)
        }
    }
}
