use std::{io::Write as _, process::ExitCode, time::Duration};

use clap::{Parser, Subcommand};
use lv_config::Config;
use opentelemetry_sdk::trace::SdkTracerProvider;
use tracing_subscriber::{EnvFilter, Layer as _, layer::SubscriberExt, util::SubscriberInitExt};

#[derive(Parser)]
#[command(
    name = "llmvega",
    version,
    about = "LLMVega AI gateway",
    after_help = "Management commands come from the management API: `llmvega commands` lists them, and\n\
                  `llmvega <command> --help` describes one (`llmvega keys create --help`)."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the gateway.
    Serve {
        #[arg(long, short, env = "LV_CONFIG", default_value = "llmvega.yaml")]
        config: String,
    },
    /// Validate a config file without starting the server or changing the database (also
    /// `llmvega config check`). Connects to the database, Redis and secret managers it names.
    Check {
        #[arg(long, short, env = "LV_CONFIG", default_value = "llmvega.yaml")]
        config: String,
    },
    /// Print the management API's OpenAPI document.
    Openapi,
    /// Print the configuration file's JSON Schema, for editors that check YAML against one.
    ConfigSchema,
    /// Apply database migrations (the `database` section of the config) and exit.
    Migrate {
        #[arg(long, short, env = "LV_CONFIG", default_value = "llmvega.yaml")]
        config: String,
    },
    /// Remove audit entries older than this many days, which the gateway itself can never do. Connects
    /// as a role that row-level security does not apply to, from the variable `LV_AUDIT_ADMIN_URL`.
    PurgeAudit {
        #[arg(long)]
        older_than_days: i64,
    },
    /// Move every secret stored in the database to the key `secrets.active` names, and exit. All
    /// running instances must already hold that key. Also `llmvega keys rotate-kek`.
    RotateSecrets {
        #[arg(long, short, env = "LV_CONFIG", default_value = "llmvega.yaml")]
        config: String,
    },
    /// Convert another gateway's `model_list` configuration into a LLMVega one, naming whatever
    /// could not be converted.
    Import {
        /// The configuration to convert.
        file: String,
        /// Where to write the result; printed when left out.
        #[arg(long, short)]
        out: Option<String>,
    },
    /// Sign in through a browser and keep a short-lived key for the management commands.
    Login {
        #[arg(long, env = "LLMVEGA_URL", default_value = "http://127.0.0.1:4000")]
        url: String,
        /// Print the page to open instead of opening it.
        #[arg(long)]
        no_browser: bool,
    },
    /// Forget the key `llmvega login` kept.
    Logout,
    /// List every management command.
    Commands,
    /// Exit 0 when the gateway at `url` is ready to serve, for container health checks (the images
    /// have no shell or curl).
    Health {
        #[arg(long, default_value = "http://127.0.0.1:4000/readyz")]
        url: String,
    },
    /// Prepare a new instance: generate its secrets, then make its first owner.
    #[command(subcommand)]
    Setup(Setup),
    #[command(external_subcommand)]
    Api(Vec<String>),
}

#[derive(Subcommand)]
enum Setup {
    /// Generate the master key, pepper and secrets key into `llmvega.env` (readable only by you),
    /// and a starter `llmvega.yaml` if there is none. Never replaces an existing `llmvega.env`.
    Init {
        /// The directory to write into.
        #[arg(long, default_value = ".")]
        dir: String,
    },
    /// Invite the first owner of the instance, who signs up through the link printed. Refused once
    /// an owner exists; after it, the master key can be removed from the configuration.
    Owner {
        #[arg(long, short, env = "LV_CONFIG", default_value = "llmvega.yaml")]
        config: String,
        /// The owner's email address.
        #[arg(long)]
        email: String,
    },
}

/// `llmvega config check` and `llmvega keys rotate-kek` are other names for `check` and
/// `rotate-secrets`; `keys …` and `config …` otherwise go to the management API.
fn arguments() -> Vec<String> {
    let mut args: Vec<String> = std::env::args().collect();
    let renamed = match args.get(1..3) {
        Some([a, b]) if a == "config" && b == "check" => Some("check"),
        Some([a, b]) if a == "keys" && b == "rotate-kek" => Some("rotate-secrets"),
        _ => None,
    };
    if let Some(name) = renamed {
        args.splice(1..3, [name.to_string()]);
    }
    args
}

fn import(file: &str, out: Option<&str>) -> Result<(), String> {
    let text = std::fs::read_to_string(file).map_err(|e| format!("cannot read {file}: {e}"))?;
    let registry = lv_providers::ProviderRegistry::builtin();
    let imported = lv_config::import::import(&text, &|p| registry.get(p).is_some())?;
    match out {
        Some(path) => std::fs::write(path, &imported.yaml).map_err(|e| format!("cannot write {path}: {e}"))?,
        None => print!("{}", imported.yaml),
    }
    if imported.notes.is_empty() {
        eprintln!("everything was converted");
    } else {
        eprintln!("{} things to look at:", imported.notes.len());
        for note in &imported.notes {
            eprintln!("  - {note}");
        }
    }
    Ok(())
}

async fn login(url: &str, browser: bool) -> Result<String, String> {
    let path = lv_gateway::command_line::credentials_path().ok_or("cannot tell where to keep the key: set HOME")?;
    let show = |page: &str, code: &str| {
        eprintln!("Open {page}\nand check that it shows the code {code}.");
        if browser {
            lv_gateway::command_line::open_browser(page);
        }
        eprintln!("Waiting for approval…");
    };
    let creds = lv_gateway::command_line::login(url, &show).await?;
    lv_gateway::command_line::save_credentials(&path, &creds)?;
    let until = creds.expires_at.as_deref().map(|t| format!(" until {t}")).unwrap_or_default();
    Ok(format!("Signed in to {}{until}. The key is kept in {}.", creds.url, path.display()))
}

async fn api(args: &[String]) -> ExitCode {
    let spec = match serde_json::to_value(lv_gateway::openapi()) {
        Ok(spec) => spec,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    match lv_gateway::command_line::run(&spec, args, lv_gateway::command_line::default_target()).await {
        Ok(answer) => {
            let mut out = std::io::stdout().lock();
            let written = match answer {
                lv_gateway::command_line::Answer::Json(v) => {
                    writeln!(out, "{}", serde_json::to_string_pretty(&v).unwrap_or_default())
                }
                lv_gateway::command_line::Answer::Bytes(b) => out.write_all(&b),
                lv_gateway::command_line::Answer::Help(text) => write!(out, "{text}"),
                lv_gateway::command_line::Answer::Nothing => Ok(()),
            };
            match written.and_then(|()| out.flush()) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("{e}");
                    ExitCode::FAILURE
                }
            }
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

async fn setup_owner(path: &str, email: &str) -> Result<String, String> {
    let cfg = lv_gateway::load_config(path).await?;
    let state = lv_gateway::AppState::from_config(&cfg).await?;
    let (token, link, expires) = lv_gateway::setup::first_owner(&state, email).await?;
    let open = match link {
        Some(link) => format!("Open this link to choose a password, before {expires}:\n{link}"),
        None => format!(
            "Open <dashboard address>/accept-invitation?token={token} to choose a password, before {expires}.\n\
             (Set server.public_url to the dashboard's address to have the full link printed.)"
        ),
    };
    Ok(format!(
        "{open}\nOnce you have signed in, the master key can be removed from the configuration: the gateway then\n\
         runs on people's sign-ins and the keys they make."
    ))
}

/// Settings a production instance must not start with; in `development` they are only logged.
fn unsafe_settings(cfg: &Config) -> Result<(), String> {
    for warning in cfg.development_warnings() {
        tracing::warn!("{warning} (allowed because server.environment is development)");
    }
    let problems = cfg.production_problems();
    if problems.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "not safe to run in production:\n  - {}\n(set server.environment: development for a local instance)",
            problems.join("\n  - ")
        ))
    }
}

async fn migrate(path: &str) -> Result<(), String> {
    let cfg = lv_gateway::load_config(path).await?;
    let db = cfg.database.as_ref().ok_or("the config has no `database` section")?;
    let store = lv_gateway::connect_database(db).await?;
    store.migrate().await.map_err(|e| format!("migration failed: {e}"))
}

async fn rotate_secrets(path: &str) -> Result<u64, String> {
    let cfg = lv_gateway::load_config(path).await?;
    let state = lv_gateway::AppState::from_config(&cfg).await?;
    lv_gateway::rotate_stored_secrets(&state).await
}

async fn purge_audit(days: i64) -> Result<u64, String> {
    let url = std::env::var("LV_AUDIT_ADMIN_URL").map_err(|_| "set LV_AUDIT_ADMIN_URL to connect with".to_string())?;
    let store = lv_store::Store::connect(&url, 2).await.map_err(|e| format!("cannot connect to the database: {e}"))?;
    store.purge_audit(days).await.map_err(|e| e.to_string())
}

/// Starts logging, and sending traces if that is configured. The answer is shut down on the way out.
fn init_logging(tracing_config: Option<&lv_config::TracingConfig>) -> Result<Option<SdkTracerProvider>, String> {
    let filter = EnvFilter::try_from_env("LV_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    let provider = match tracing_config.filter(|c| c.enabled) {
        Some(config) => Some(lv_gateway::tracer_provider(config)?),
        None => None,
    };
    let traces = provider.as_ref().zip(tracing_config).map(|(p, c)| lv_gateway::trace_layer(p, &c.service_name));
    let registry = tracing_subscriber::registry().with(traces);
    if std::env::var("LV_LOG_FORMAT").as_deref() == Ok("json") {
        registry.with(tracing_subscriber::fmt::layer().json().with_filter(filter)).init();
    } else {
        registry.with(tracing_subscriber::fmt::layer().with_filter(filter)).init();
    }
    if let Some(config) = tracing_config.filter(|c| c.enabled && c.propagate_upstream) {
        tracing::debug!(service = %config.service_name, "providers will be sent traceparent");
        lv_gateway::send_trace_context_upstream();
    }
    Ok(provider)
}

/// Checks a configuration by building what serving it would, connecting to its database, Redis and
/// secret managers, but changing nothing: a database a release behind is reported, not migrated.
async fn check(path: &str) -> Result<String, String> {
    let mut cfg = lv_gateway::load_config(path).await?;
    unsafe_settings(&cfg)?;
    if let Some(db) = cfg.database.as_mut() {
        let store = lv_gateway::connect_database(db).await?;
        let pending =
            store.pending_migrations().await.map_err(|e| format!("cannot read the database's migrations: {e}"))?;
        if pending > 0 {
            return Ok(format!(
                "OK so far: the database needs {pending} migrations (`llmvega migrate`), and what depends on \
                 them is checked once they are applied"
            ));
        }
        db.auto_migrate = false;
    }
    lv_gateway::AppState::from_config(&cfg).await?;
    let deployments: usize = cfg.model_groups.iter().map(|g| g.deployments.len()).sum();
    Ok(format!("OK ({} model groups, {deployments} deployments)", cfg.model_groups.len()))
}

#[tokio::main]
async fn main() -> ExitCode {
    // Before anything opens a TLS connection: several TLS providers are built in, and what takes
    // the process's choice panics unless one has been made.
    lv_router::choose_tls_provider();
    let command = Cli::parse_from(arguments()).command;
    // Tracing is configured, so serving reads its configuration before logging starts, once: its
    // secrets come from secret managers.
    let serving = match &command {
        Command::Serve { config } => Some(lv_gateway::load_config(config).await),
        _ => None,
    };
    let tracing_config = serving.as_ref().and_then(|c| c.as_ref().ok()).map(|c| &c.tracing);
    let trace_provider = match init_logging(tracing_config) {
        Ok(provider) => provider,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let code = run(command, serving).await;
    if let Some(provider) = trace_provider
        && let Err(e) = provider.shutdown()
    {
        tracing::warn!(error = %e, "could not send the last traces");
    }
    code
}

async fn run(command: Command, serving: Option<Result<Config, String>>) -> ExitCode {
    match command {
        Command::Import { file, out } => match import(&file, out.as_deref()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("{file}: {e}");
                ExitCode::FAILURE
            }
        },
        Command::Login { url, no_browser } => match login(&url, !no_browser).await {
            Ok(done) => {
                println!("{done}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        },
        Command::Logout => match lv_gateway::command_line::credentials_path() {
            Some(path) => match lv_gateway::command_line::logout(&path).await {
                Ok(true) => {
                    println!("Signed out: the key is deleted.");
                    ExitCode::SUCCESS
                }
                Ok(false) => {
                    println!("Signed out here, but the gateway did not delete the key: it works until it expires.");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    println!("{e}");
                    ExitCode::SUCCESS
                }
            },
            None => ExitCode::SUCCESS,
        },
        Command::Health { url } => {
            let client = reqwest::Client::builder().timeout(Duration::from_secs(5)).build();
            match client.map(|c| c.get(&url)) {
                Ok(request) => match request.send().await {
                    Ok(resp) if resp.status().is_success() => ExitCode::SUCCESS,
                    Ok(resp) => {
                        eprintln!("{url}: {}", resp.status());
                        ExitCode::FAILURE
                    }
                    Err(e) => {
                        eprintln!("{url}: {}", e.without_url());
                        ExitCode::FAILURE
                    }
                },
                Err(e) => {
                    eprintln!("{e}");
                    ExitCode::FAILURE
                }
            }
        }
        Command::Commands => match serde_json::to_value(lv_gateway::openapi()) {
            Ok(spec) => {
                print!("{}", lv_gateway::command_line::listing(&lv_gateway::command_line::operations(&spec)));
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        },
        Command::Api(args) => api(&args).await,
        Command::Setup(Setup::Init { dir }) => {
            match lv_gateway::setup::init(std::path::Path::new(&dir), &lv_gateway::setup::Secrets::generate()) {
                Ok(written) => {
                    for path in written {
                        println!("wrote {}", path.display());
                    }
                    println!(
                        "Next: fill in LV_DATABASE_URL and a provider key in llmvega.env, load it into the environment,\n\
                         run `llmvega migrate`, start `llmvega serve`, then `llmvega setup owner --email you@example.com`."
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("{e}");
                    ExitCode::FAILURE
                }
            }
        }
        Command::Setup(Setup::Owner { config, email }) => match setup_owner(&config, &email).await {
            Ok(done) => {
                println!("{done}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{config}: {e}");
                ExitCode::FAILURE
            }
        },
        Command::Openapi => {
            println!("{}", serde_json::to_string_pretty(&lv_gateway::openapi()).unwrap_or_default());
            ExitCode::SUCCESS
        }
        Command::ConfigSchema => {
            println!("{}", serde_json::to_string_pretty(&lv_config::schema()).unwrap_or_default());
            ExitCode::SUCCESS
        }
        Command::Migrate { config } => match migrate(&config).await {
            Ok(()) => {
                println!("{config}: database is up to date");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{config}: {e}");
                ExitCode::FAILURE
            }
        },
        Command::PurgeAudit { older_than_days } => match purge_audit(older_than_days).await {
            Ok(count) => {
                println!("removed {count} audit entries older than {older_than_days} days");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        },
        Command::RotateSecrets { config } => match rotate_secrets(&config).await {
            Ok(count) => {
                println!("{count} stored secrets now use the active key");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        },
        Command::Check { config } => match check(&config).await {
            Ok(said) => {
                println!("{config}: {said}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{config}: {e}");
                ExitCode::FAILURE
            }
        },
        Command::Serve { config } => {
            let loaded = match serving {
                Some(loaded) => loaded,
                None => lv_gateway::load_config(&config).await,
            };
            let built = match loaded.and_then(|cfg| unsafe_settings(&cfg).map(|()| cfg)) {
                Ok(cfg) => lv_gateway::AppState::from_config(&cfg).await.map(|state| (cfg, state)),
                Err(e) => Err(e),
            };
            let (cfg, state) = match built {
                Ok(v) => v,
                Err(e) => {
                    tracing::error!("{config}: {e}");
                    return ExitCode::FAILURE;
                }
            };
            if let Some(owner) = cfg.first_owner() {
                match lv_gateway::setup::make_first_owner(&state, &owner.email, &owner.password).await {
                    Ok(true) => tracing::info!("made {} the owner (auth.first_owner)", owner.email.trim()),
                    Ok(false) => {}
                    Err(e) => {
                        tracing::error!("{config}: {e}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            match lv_gateway::setup::has_administrator(&state).await {
                Ok(true) => {}
                Ok(false) => {
                    tracing::error!(
                        "{config}: there is no auth.master_key and no owner yet, so nobody could administer this \
                         instance: set the master key, start, and run `llmvega setup owner --email …`"
                    );
                    return ExitCode::FAILURE;
                }
                Err(e) => {
                    tracing::error!("{config}: cannot tell whether an owner exists: {e}");
                    return ExitCode::FAILURE;
                }
            }
            if state.master_key.is_none() && state.store.is_none() {
                tracing::warn!(
                    "authentication is DISABLED (auth.allow_unauthenticated: true); do not expose this instance"
                );
            }
            lv_gateway::spawn_background_tasks(&state, &cfg);
            let addr = format!("{}:{}", cfg.server.host, cfg.server.port);
            let listener = match tokio::net::TcpListener::bind(&addr).await {
                Ok(l) => l,
                Err(e) => {
                    tracing::error!("cannot bind {addr}: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let body_limit = cfg.server.request_body_limit_mb * 1024 * 1024;
            let grace = Duration::from_secs(cfg.server.shutdown_grace_secs);
            let result = match &cfg.server.tls {
                Some(tls) => {
                    let tls_config =
                        lv_gateway::tls::Certificates::load(&tls.cert_file, &tls.key_file).and_then(|certs| {
                            certs.watch(Duration::from_secs(tls.reload_secs));
                            certs.server_config()
                        });
                    let listener = match tls_config
                        .and_then(|c| lv_gateway::tls::listen(listener, c).map_err(|e| e.to_string()))
                    {
                        Ok(l) => l,
                        Err(e) => {
                            tracing::error!("{config}: {e}");
                            return ExitCode::FAILURE;
                        }
                    };
                    tracing::info!(%addr, models = ?state.engine.models(), "llmvega gateway listening with TLS");
                    lv_gateway::serve_with_shutdown(listener, state, body_limit, grace, lv_gateway::shutdown_signal())
                        .await
                }
                None => {
                    tracing::info!(%addr, models = ?state.engine.models(), "llmvega gateway listening");
                    lv_gateway::serve_with_shutdown(listener, state, body_limit, grace, lv_gateway::shutdown_signal())
                        .await
                }
            };
            match result {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    tracing::error!("server error: {e}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}
