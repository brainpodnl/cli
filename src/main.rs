use std::io::{self, IsTerminal as _};
use std::process::ExitCode;
use std::sync::OnceLock;

use anyhow::{Result, anyhow};
use clap::{CommandFactory as _, Parser};
use serde_json::{Value, json};

mod agent;
mod auth;
mod client;
mod cmd;
mod config;
mod describe;
mod detect;
mod image;
mod openapi;
mod output;
mod s3;
mod tunnel;
mod update;

use client::{ApiError, Client};
use cmd::Command;
use config::{
    Config, DEFAULT_CONTROL_PLANE_ENDPOINT, DEFAULT_DASHBOARD_ENDPOINT, DEFAULT_ENDPOINT,
    DEFAULT_REGISTRY_ENDPOINT, DEFAULT_S3_ENDPOINT,
};

const UPGRADE_URL: &str = "https://console.brainpod.io/onboarding?upgrade=1";

#[derive(Debug, Parser)]
#[command(
    name = "brainpod",
    version = env!("BRAINPOD_VERSION"),
    about = "Manage Brainpod deployments, images, resources, object storage, and database tunnels",
    after_help = "For machine-readable command metadata, run `brainpod describe --json`."
)]
pub(crate) struct Opts {
    /// Emit JSON instead of line-oriented text (NDJSON for login and event watches)
    #[arg(long, global = true)]
    json: bool,

    /// Brainpod API endpoint (overrides environment and config)
    #[arg(long, global = true)]
    endpoint: Option<String>,

    /// Brainpod API token (overrides environment and config)
    #[arg(long, global = true)]
    api_token: Option<String>,

    /// Brainpod control-plane gRPC endpoint (overrides environment and config)
    #[arg(long, global = true)]
    control_plane_endpoint: Option<String>,

    /// Brainpod registry endpoint (overrides environment and config)
    #[arg(long, global = true)]
    registry_endpoint: Option<String>,

    /// S3 gateway base origin; the selected Pod is prepended to its hostname
    #[arg(long, global = true)]
    s3_endpoint: Option<String>,

    /// Default pod for pod-scoped commands
    #[arg(long, global = true)]
    pod: Option<String>,

    /// Chat whose session console this command reports into
    #[arg(long, global = true)]
    session: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[tokio::main]
async fn main() -> ExitCode {
    let opts = Opts::parse();
    let json_output = opts.json;
    if let Err(error) = install_crypto_provider() {
        write_error(&error, json_output);
        return ExitCode::FAILURE;
    }
    agent::configure(opts.session.clone());

    // Started before the command so the two run side by side: whatever the
    // command spends talking to the API is time this costs nobody.
    let update = update::start(json_output);

    let code = match run(opts).await {
        Ok(value) => match output::write(value, json_output).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) if is_broken_pipe(&error) => ExitCode::SUCCESS,
            Err(error) => {
                write_error(&error, json_output);
                ExitCode::FAILURE
            }
        },
        Err(error) if is_broken_pipe(&error) => ExitCode::SUCCESS,
        Err(error) => {
            write_error(&error, json_output);
            ExitCode::FAILURE
        }
    };

    update.notify().await;
    code
}

async fn run(opts: Opts) -> Result<output::CommandOutput> {
    let json = opts.json;
    let show_progress = !json && io::stderr().is_terminal();

    if let Command::Describe(args) = &opts.command {
        if openapi::is_resource_path(&args.command) {
            let resource_description = openapi::describe(&args.command, || {
                api_endpoint(
                    opts.endpoint.clone(),
                    environment("BRAINPOD_API_ENDPOINT"),
                    || Ok(Config::load(&Config::path()?)?.endpoint),
                )
            })
            .await?;
            if args.command.len() == 1 {
                let mut description = describe::generate(Opts::command(), &args.command)?;
                description
                    .as_object_mut()
                    .ok_or_else(|| anyhow!("CLI description is not a JSON object"))?
                    .insert("resourceSchemas".to_owned(), resource_description);
                return Ok(output::CommandOutput::new(
                    description,
                    output::View::Describe,
                ));
            }

            return Ok(output::CommandOutput::new(
                resource_description,
                output::View::ResourceSchema,
            ));
        }

        return Ok(output::CommandOutput::new(
            describe::generate(Opts::command(), &args.command)?,
            output::View::Describe,
        ));
    }

    if let Command::Detect(args) = opts.command {
        return detect::handle(args);
    }

    let config_path = Config::path()?;
    let mut config = Config::load(&config_path)?;

    let endpoint = api_endpoint(opts.endpoint, environment("BRAINPOD_API_ENDPOINT"), || {
        Ok(config.endpoint.clone())
    })?;
    let api_token = opts
        .api_token
        .or_else(|| environment("BRAINPOD_API_TOKEN"))
        .or_else(|| config.api_token.clone());
    let control_plane_endpoint = opts
        .control_plane_endpoint
        .or_else(|| environment("BRAINPOD_CONTROL_PLANE_ENDPOINT"))
        .or_else(|| config.control_plane_endpoint.clone())
        .unwrap_or_else(|| DEFAULT_CONTROL_PLANE_ENDPOINT.to_owned());
    let dashboard_endpoint = environment("BRAINPOD_DASHBOARD_ENDPOINT")
        .unwrap_or_else(|| DEFAULT_DASHBOARD_ENDPOINT.to_owned());
    let registry_endpoint = opts
        .registry_endpoint
        .or_else(|| environment("BRAINPOD_REGISTRY_ENDPOINT"))
        .or_else(|| config.registry_endpoint.clone())
        .unwrap_or_else(|| DEFAULT_REGISTRY_ENDPOINT.to_owned());
    let s3_endpoint = opts
        .s3_endpoint
        .or_else(|| environment("BRAINPOD_S3_ENDPOINT"))
        .or_else(|| config.s3_endpoint.clone())
        .unwrap_or_else(|| DEFAULT_S3_ENDPOINT.to_owned());
    let pod = opts
        .pod
        .or_else(|| environment("BRAINPOD_POD"))
        .or_else(|| config.pod.clone());

    if cmd::needs_api_token(&opts.command) && api_token.is_none() {
        return Err(anyhow!(
            "API token is required; run `brainpod login`, pass --api-token, set BRAINPOD_API_TOKEN, or run `brainpod config set api-token <token>`"
        ));
    }
    let client = if cmd::needs_client(&opts.command) {
        Some(Client::try_new(
            &endpoint,
            api_token
                .as_deref()
                .ok_or_else(|| anyhow!("API token is required"))?,
        )?)
    } else {
        None
    };

    if let Some(pod) = pod.as_deref()
        && cmd::needs_client(&opts.command)
    {
        agent::adopt(pod, &dashboard_endpoint);
    }

    cmd::handle(
        opts.command,
        cmd::CommandContext {
            client: client.as_ref(),
            endpoint: &endpoint,
            control_plane_endpoint: &control_plane_endpoint,
            dashboard_endpoint: &dashboard_endpoint,
            pod: pod.as_deref(),
            api_token: api_token.as_deref(),
            registry_endpoint: &registry_endpoint,
            s3_endpoint: &s3_endpoint,
            config: &mut config,
            config_path: &config_path,
            show_progress,
            json,
        },
    )
    .await
}

fn install_crypto_provider() -> Result<()> {
    static INSTALL: OnceLock<std::result::Result<(), ()>> = OnceLock::new();
    let installed = INSTALL.get_or_init(|| {
        if rustls::crypto::CryptoProvider::get_default().is_some() {
            Ok(())
        } else {
            rustls::crypto::ring::default_provider()
                .install_default()
                .map_err(|_| ())
        }
    });
    installed
        .as_ref()
        .map(|_| ())
        .map_err(|_| anyhow!("failed to install the rustls ring crypto provider"))
}

pub(crate) fn http_client_builder() -> Result<reqwest::ClientBuilder> {
    install_crypto_provider()?;
    Ok(reqwest::Client::builder())
}

/// Resolves the API endpoint: flag, then `BRAINPOD_API_ENDPOINT`, then the configured
/// endpoint (loaded only when needed), then the production default.
fn api_endpoint(
    flag: Option<String>,
    environment: Option<String>,
    config: impl FnOnce() -> Result<Option<String>>,
) -> Result<String> {
    if let Some(endpoint) = flag.or(environment) {
        return Ok(endpoint);
    }
    Ok(config()?.unwrap_or_else(|| DEFAULT_ENDPOINT.to_owned()))
}

pub(crate) fn environment(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

fn write_error(error: &anyhow::Error, json_output: bool) {
    let api_error = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<ApiError>());

    if json_output {
        let value = match api_error {
            Some(api_error) => api_error_json(api_error),
            None => json!({
                "error": {
                    "code": "CLI_ERROR",
                    "message": format!("{error:#}"),
                }
            }),
        };
        match serde_json::to_string(&value) {
            Ok(value) => eprintln!("{value}"),
            Err(_) => eprintln!(
                "{{\"error\":{{\"code\":\"CLI_ERROR\",\"message\":\"failed to serialize error\"}}}}"
            ),
        }
    } else {
        eprintln!("error: {error:#}");
        if api_error.is_some_and(ApiError::is_account_limit_error) {
            eprintln!("Add your payment details to increase your account limits: {UPGRADE_URL}");
        }
    }
}

fn api_error_json(api_error: &ApiError) -> Value {
    let mut body = api_error.body.clone();
    if let Some(error) = body.get_mut("error").and_then(Value::as_object_mut) {
        error.insert("httpStatus".to_owned(), json!(api_error.status.as_u16()));
        if api_error.is_account_limit_error() {
            error.insert(
                "resolution".to_owned(),
                json!("Add your payment details to increase your account limits"),
            );
            error.insert("upgradeUrl".to_owned(), json!(UPGRADE_URL));
        }
        body
    } else {
        json!({
            "error": {
                "code": "API_ERROR",
                "message": api_error.to_string(),
                "httpStatus": api_error.status.as_u16(),
                "response": body,
            }
        })
    }
}

fn is_broken_pipe(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .map(std::io::Error::kind)
            .or_else(|| {
                cause
                    .downcast_ref::<serde_json::Error>()
                    .and_then(serde_json::Error::io_error_kind)
            })
            == Some(std::io::ErrorKind::BrokenPipe)
    })
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::{Command, Opts};

    #[test]
    fn handles_broken_pipes_wrapped_by_json_serialization() {
        struct FailedWriter(std::io::ErrorKind);

        impl std::io::Write for FailedWriter {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(self.0.into())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        for kind in [
            std::io::ErrorKind::BrokenPipe,
            std::io::ErrorKind::PermissionDenied,
        ] {
            let expected = kind == std::io::ErrorKind::BrokenPipe;
            let error = serde_json::to_writer(FailedWriter(kind), &serde_json::json!({"value": 1}))
                .unwrap_err();
            assert_eq!(
                super::is_broken_pipe(&anyhow::Error::new(error).context("write output")),
                expected
            );
            assert_eq!(
                super::is_broken_pipe(&anyhow::Error::new(std::io::Error::from(kind))),
                expected
            );
        }
        let error = serde_json::from_str::<serde_json::Value>("invalid").unwrap_err();
        assert!(!super::is_broken_pipe(&error.into()));
    }

    #[test]
    fn parses_describe_path() {
        let opts = Opts::try_parse_from(["brainpod", "describe", "resource", "create"]).unwrap();

        let Command::Describe(args) = opts.command else {
            panic!("expected describe command");
        };
        assert_eq!(
            args.command,
            vec!["resource".to_owned(), "create".to_owned()]
        );
    }

    #[test]
    fn parses_resource_variables_for_a_whole_pod() {
        let opts =
            Opts::try_parse_from(["brainpod", "--pod", "my-pod", "resource", "variables"]).unwrap();

        assert!(matches!(opts.command, Command::Resource(_)));
        assert!(super::cmd::needs_client(&opts.command));
    }

    #[test]
    fn parses_resource_variables_for_one_resource() {
        let opts = Opts::try_parse_from([
            "brainpod",
            "--pod",
            "my-pod",
            "resource",
            "variables",
            "postgres",
            "db",
        ])
        .unwrap();

        assert!(matches!(opts.command, Command::Resource(_)));
    }

    #[test]
    fn rejects_resource_variables_with_a_kind_but_no_name() {
        let result = Opts::try_parse_from(["brainpod", "resource", "variables", "postgres"]);

        assert!(result.is_err());
    }

    #[test]
    fn parses_login_without_browser() {
        let opts = Opts::try_parse_from(["brainpod", "--json", "login", "--no-browser"]).unwrap();

        assert!(opts.json);
        let Command::Login(args) = opts.command else {
            panic!("expected login command");
        };
        assert!(args.no_browser);
    }

    #[test]
    fn defaults_login_to_opening_a_browser() {
        let opts = Opts::try_parse_from(["brainpod", "login"]).unwrap();

        let Command::Login(args) = opts.command else {
            panic!("expected login command");
        };
        assert!(!args.no_browser);
    }

    fn parse_api(arguments: &[&str]) -> super::cmd::ApiArgs {
        let opts = Opts::try_parse_from(["brainpod", "api"].iter().chain(arguments)).unwrap();
        let Command::Api(args) = opts.command else {
            panic!("expected api command");
        };
        args
    }

    #[test]
    fn defaults_api_method_to_get() {
        assert_eq!(parse_api(&["/v1/me"]).method(), reqwest::Method::GET);
    }

    #[test]
    fn defaults_api_method_to_post_with_input() {
        assert_eq!(
            parse_api(&["/v1/pods/{pod}/secrets", "--input", "secret.json"]).method(),
            reqwest::Method::POST
        );
    }

    #[test]
    fn prefers_an_explicit_api_method() {
        assert_eq!(
            parse_api(&["-X", "PUT", "/v1/x", "--input", "-"]).method(),
            reqwest::Method::PUT
        );
        assert_eq!(
            parse_api(&["--method", "delete", "/v1/x"]).method(),
            reqwest::Method::DELETE
        );
    }

    #[test]
    fn parses_repeated_api_query_parameters() {
        assert!(
            Opts::try_parse_from(["brainpod", "api", "/v1/x", "-q", "a=1", "--query", "b="])
                .is_ok()
        );
        assert!(Opts::try_parse_from(["brainpod", "api", "/v1/x", "-q", "novalue"]).is_err());
        assert!(Opts::try_parse_from(["brainpod", "api", "/v1/x", "-X", "HEAD"]).is_err());
    }

    #[test]
    fn api_needs_an_api_token() {
        let opts = Opts::try_parse_from(["brainpod", "api", "/v1/me"]).unwrap();
        assert!(super::cmd::needs_api_token(&opts.command));
    }

    #[test]
    fn rejects_rollback_wait_without_deploy() {
        let result = Opts::try_parse_from(["brainpod", "rollback", "rev", "--wait"]);

        assert!(result.is_err());
    }

    #[test]
    fn parses_rollback_deploy_and_wait() {
        let opts =
            Opts::try_parse_from(["brainpod", "rollback", "rev", "--deploy", "--wait"]).unwrap();

        assert!(matches!(opts.command, Command::Rollback(_)));
    }

    #[test]
    fn parses_api_token() {
        let opts =
            Opts::try_parse_from(["brainpod", "--api-token", "brain_example", "whoami"]).unwrap();

        assert_eq!(opts.api_token.as_deref(), Some("brain_example"));
    }

    #[test]
    fn rejects_api_key_flag() {
        let result = Opts::try_parse_from(["brainpod", "--api-key", "brain_example", "whoami"]);

        assert!(result.is_err());
    }

    #[test]
    fn resolves_api_endpoint_by_precedence() {
        let config = || Ok(Some("https://config.example".to_owned()));
        let flag = Some("https://flag.example".to_owned());
        let env = Some("https://env.example".to_owned());

        assert_eq!(
            super::api_endpoint(flag, env.clone(), config).unwrap(),
            "https://flag.example"
        );
        assert_eq!(
            super::api_endpoint(None, env, || panic!("config must not be loaded")).unwrap(),
            "https://env.example"
        );
        assert_eq!(
            super::api_endpoint(None, None, config).unwrap(),
            "https://config.example"
        );
        assert_eq!(
            super::api_endpoint(None, None, || Ok(None)).unwrap(),
            super::DEFAULT_ENDPOINT
        );
    }

    #[test]
    fn parses_storage_providers() {
        let opts = Opts::try_parse_from(["brainpod", "storage", "providers"]).unwrap();

        assert!(matches!(opts.command, Command::Storage(_)));
        assert!(super::cmd::needs_client(&opts.command));
    }

    #[test]
    fn parses_cluster_list() {
        let opts = Opts::try_parse_from(["brainpod", "cluster", "list"]).unwrap();

        assert!(matches!(opts.command, Command::Cluster(_)));
        assert!(super::cmd::needs_client(&opts.command));
    }

    #[test]
    fn parses_database_tunnel() {
        let opts = Opts::try_parse_from([
            "brainpod",
            "--pod",
            "my-pod",
            "tunnel",
            "db",
            "127.0.0.1:15432",
            "--skip-preflight",
        ])
        .unwrap();

        let Command::Tunnel(args) = &opts.command else {
            panic!("expected tunnel command");
        };
        assert_eq!(args.resource, "db");
        assert_eq!(args.listen_address.unwrap().port(), 15432);
        assert!(args.skip_preflight);
        assert!(super::cmd::needs_client(&opts.command));
        assert!(super::cmd::needs_api_token(&opts.command));
    }

    #[test]
    fn parses_image_build() {
        let opts = Opts::try_parse_from([
            "brainpod",
            "--pod",
            "my-pod",
            "image",
            "build",
            "api",
            "./service",
            "--tag",
            "v1",
            "--builder",
            "dockerfile",
            "--output",
            "api.oci",
        ])
        .unwrap();

        assert!(matches!(opts.command, Command::Image(_)));
        assert!(super::cmd::needs_client(&opts.command));
    }

    #[test]
    fn parses_image_list() {
        let opts = Opts::try_parse_from([
            "brainpod",
            "--pod",
            "my-pod",
            "image",
            "list",
            "--search",
            "worker",
            "--visibility",
            "pod",
            "--limit",
            "10",
            "--offset",
            "20",
        ])
        .unwrap();

        assert!(matches!(opts.command, Command::Image(_)));
        assert!(super::cmd::needs_client(&opts.command));
    }

    #[test]
    fn parses_image_inspect() {
        let opts = Opts::try_parse_from([
            "brainpod",
            "image",
            "inspect",
            "ubuntu",
            "latest",
            "--visibility",
            "public",
        ])
        .unwrap();

        assert!(matches!(opts.command, Command::Image(_)));
    }

    #[test]
    fn parses_image_inspect_with_default_visibility() {
        let opts = Opts::try_parse_from(["brainpod", "image", "inspect", "api", "latest"]).unwrap();

        assert!(matches!(opts.command, Command::Image(_)));
    }

    #[test]
    fn rejects_invalid_image_list_limit() {
        let result = Opts::try_parse_from(["brainpod", "image", "list", "--limit", "101"]);

        assert!(result.is_err());
    }

    #[test]
    fn parses_image_platform_override() {
        let opts = Opts::try_parse_from([
            "brainpod",
            "image",
            "build",
            "api",
            "--platform",
            "linux/arm64",
        ])
        .unwrap();

        assert!(matches!(opts.command, Command::Image(_)));
    }

    #[test]
    fn parses_event_watch() {
        let opts = Opts::try_parse_from([
            "brainpod",
            "events",
            "--watch",
            "--kind",
            "platform",
            "--resource",
            "urn:brain:app:default:worker",
            "--duration",
            "20",
            "--last-event-id",
            "event-1",
        ])
        .unwrap();

        assert!(matches!(opts.command, Command::Events(_)));
    }

    #[test]
    fn parses_events_without_kind() {
        let opts = Opts::try_parse_from([
            "brainpod",
            "events",
            "--resource",
            "urn:brain:route:default:public",
        ])
        .unwrap();

        assert!(matches!(opts.command, Command::Events(_)));
    }

    #[test]
    fn accepts_event_resource_name() {
        let opts = Opts::try_parse_from(["brainpod", "events", "--resource", "api"]).unwrap();

        assert!(matches!(opts.command, Command::Events(_)));
    }

    #[test]
    fn rejects_invalid_event_watch_duration() {
        let result = Opts::try_parse_from([
            "brainpod",
            "events",
            "--watch",
            "--kind",
            "app",
            "--resource",
            "urn:brain:app:default:api",
            "--duration",
            "21",
        ]);

        assert!(result.is_err());
    }

    #[test]
    fn rejects_watch_options_without_watch() {
        let result = Opts::try_parse_from([
            "brainpod",
            "events",
            "--kind",
            "app",
            "--resource",
            "urn:brain:app:default:api",
            "--duration",
            "10",
        ]);

        assert!(result.is_err());
    }
}
