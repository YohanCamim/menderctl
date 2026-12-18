use std::{
    io::{self, IsTerminal},
    path::PathBuf,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use clap::{CommandFactory, Parser};
use clap_complete::{Shell, generate};
use dialoguer::{Confirm, Input, theme::ColorfulTheme};
use tracing_subscriber::EnvFilter;

use menderctl::{
    api::{MenderApi, is_token_rejected, is_transient},
    cli::{
        ArtifactsCommand, Cli, Command, CompletionShell, DeploymentsCommand, DevicesCommand,
        LoginArgs,
    },
    config::{RuntimeConfig, save_token},
    favorite::Favorites,
    interactive,
    models::{Deployment, DeploymentStatistics, sort_artifacts},
    portforward, terminal, ui,
};

#[tokio::main]
async fn main() {
    if let Err(error) = try_main().await {
        ui::error(format!("{error:#}"));
        std::process::exit(1);
    }
}

async fn try_main() -> Result<()> {
    let cli = Cli::parse();
    init_logging(cli.verbose);
    if cli.favorite && cli.command.is_some() {
        bail!("--favorite cannot be combined with a subcommand");
    }
    if !cli.favorite && cli.command.is_none() && !io::stdin().is_terminal() {
        Cli::command().print_help()?;
        println!();
        return Ok(());
    }
    let config = RuntimeConfig::resolve(&cli)?;
    // Scripts must fail instead of waiting for a prompt, and a wrong --token path
    // must be reported instead of being created.
    let can_login = io::stdin().is_terminal() && cli.token.is_none();
    if cli.favorite {
        let favorite = Favorites::load()?
            .for_server(&config.server)
            .cloned()
            .with_context(|| {
                format!(
                    "no favorite device is configured for {}; open the interactive interface and press Shift+F on a device",
                    config.server
                )
            })?;
        return with_token(&config, can_login, async |api, token| {
            terminal::run(api, &config.server, token, config.skip_verify, &favorite.id).await
        })
        .await;
    }
    match cli.command.clone().unwrap_or(Command::Interactive) {
        Command::Completion { shell } => completion(shell),
        Command::Login(args) => login(&config, args).await,
        command => {
            with_token(&config, can_login, async |api, token| {
                dispatch_authenticated(command.clone(), &config, api, token).await
            })
            .await
        }
    }
}

async fn dispatch_authenticated(
    command: Command,
    config: &RuntimeConfig,
    api: &MenderApi,
    token: &str,
) -> Result<()> {
    match command {
        Command::Interactive => {
            interactive::run(api, &config.server, token, config.skip_verify).await
        }
        Command::Devices { command } => match command {
            DevicesCommand::List(args) => {
                if args.raw {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(
                            &api.list_devices_raw(args.page, args.per_page).await?
                        )?
                    );
                } else {
                    ui::legacy_devices_table(&api.list_devices(args.page, args.per_page).await?);
                }
                Ok(())
            }
            DevicesCommand::Inventory { device_id, raw } => {
                let inventory = api.inventory(&device_id).await?;
                if raw {
                    println!("{}", serde_json::to_string_pretty(&inventory)?);
                } else {
                    ui::inventory_table(&inventory, &format!("Inventory for {device_id}"))?;
                }
                Ok(())
            }
        },
        Command::Artifacts { command } => artifacts(api, command).await,
        Command::Deployments { command } => deployments(api, command).await,
        Command::Terminal { device_id } => {
            terminal::run(api, &config.server, token, config.skip_verify, &device_id).await
        }
        Command::PortForward(args) => {
            portforward::run(
                api,
                &config.server,
                token,
                config.skip_verify,
                &args.device_id,
                &args.bind_host,
                &args.mappings,
            )
            .await
        }
        Command::Cp {
            source,
            destination,
            yes,
        } => copy(api, &source, &destination, yes).await,
        Command::Login(_) | Command::Completion { .. } => unreachable!(),
    }
}

/// Run an authenticated command. When the server rejects the saved token, usually
/// because it expired, log in and run the command once more.
async fn with_token(
    config: &RuntimeConfig,
    can_login: bool,
    run: impl AsyncFn(&MenderApi, &str) -> Result<()>,
) -> Result<()> {
    let token = authenticate(config, can_login).await?;
    let api = MenderApi::new(&config.server, &token, config.skip_verify)?;
    match run(&api, &token).await {
        Err(error) if can_login && config.token_is_saved && is_token_rejected(&error) => {
            ui::warning(format!(
                "The saved token was rejected by {}; logging in again.",
                config.server
            ));
            let token = request_token(config, LoginArgs::default()).await?;
            let api = MenderApi::new(&config.server, &token, config.skip_verify)?;
            run(&api, &token).await
        }
        result => result,
    }
}

/// Return the configured token, or log in first when there is none.
async fn authenticate(config: &RuntimeConfig, can_login: bool) -> Result<String> {
    match config.require_token() {
        Ok(token) => Ok(token.to_owned()),
        Err(error) if !can_login => Err(error),
        Err(_) => {
            // Written to stderr: the standard output belongs to the command.
            ui::warning(format!(
                "No token is available for {}; logging in.",
                config.server
            ));
            request_token(config, LoginArgs::default()).await
        }
    }
}

async fn login(config: &RuntimeConfig, args: LoginArgs) -> Result<()> {
    request_token(config, args).await?;
    ui::success(format!(
        "Login successful; token saved to {}.",
        config.token_path.display()
    ));
    Ok(())
}

/// Log in, asking for the missing credentials, and save the token.
async fn request_token(config: &RuntimeConfig, args: LoginArgs) -> Result<String> {
    let theme = ColorfulTheme::default();
    let username = match args.username.or_else(|| config.login_username.clone()) {
        Some(username) => username,
        None => Input::with_theme(&theme)
            .with_prompt("Email address")
            .interact_text()?,
    };
    let password = match args.password.or_else(|| config.login_password.clone()) {
        Some(password) => password,
        None => rpassword::prompt_password("Password: ")?,
    };
    let token = MenderApi::login(
        &config.server,
        &username,
        &password,
        args.two_factor_code.as_deref(),
        config.skip_verify,
    )
    .await?;
    save_token(&config.token_path, &token)?;
    let token = String::from_utf8(token).context("the server returned an invalid token")?;
    Ok(token.trim().to_owned())
}

async fn artifacts(api: &MenderApi, command: ArtifactsCommand) -> Result<()> {
    match command {
        ArtifactsCommand::List(args) => {
            if args.list.raw {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &api.list_artifacts_raw(args.list.page, args.list.per_page)
                            .await?
                    )?
                );
            } else {
                let mut artifacts = api
                    .list_artifacts(args.list.page, args.list.per_page)
                    .await?;
                sort_artifacts(&mut artifacts, args.sort);
                ui::artifacts_table(&artifacts);
            }
        }
        ArtifactsCommand::Upload {
            artifact,
            description,
            no_progress,
        } => {
            api.upload_artifact(&artifact, &description, !no_progress)
                .await?;
            ui::success("Artifact uploaded.");
        }
        ArtifactsCommand::Download {
            artifact_id,
            destination_path,
            no_progress,
        } => {
            let path = api
                .download_artifact(&artifact_id, &destination_path, !no_progress)
                .await?;
            ui::success(format!("Artifact saved to {}.", path.display()));
        }
        ArtifactsCommand::Delete { artifact_id, yes } => {
            if yes || confirm(&format!("Permanently delete artifact {artifact_id}?"))? {
                api.delete_artifact(&artifact_id).await?;
                ui::success("Artifact deleted.");
            }
        }
        ArtifactsCommand::Deploy {
            artifact_name,
            device_ids,
            name,
            yes,
        } => {
            let target = match device_ids.as_slice() {
                [device_id] => {
                    let device_name = api.display_name(device_id).await;
                    format!("{device_name} ({device_id})")
                }
                devices => format!("{} devices", devices.len()),
            };
            if yes || confirm(&format!("Deploy {artifact_name} to {target}?"))? {
                let device_ids = device_ids.iter().map(String::as_str).collect::<Vec<_>>();
                api.deploy_many(&device_ids, &artifact_name, name.as_deref())
                    .await?;
                ui::success("Deployment created.");
            }
        }
    }
    Ok(())
}

async fn deployments(api: &MenderApi, command: DeploymentsCommand) -> Result<()> {
    match command {
        DeploymentsCommand::List(args) => {
            let page = api
                .list_deployments(
                    args.list.page,
                    args.list.per_page,
                    args.status.map(|status| status.as_str()),
                    args.search.as_deref(),
                )
                .await?;
            if args.list.raw {
                println!("{}", serde_json::to_string_pretty(&page.items)?);
            } else {
                ui::deployments_table(&page.items);
                if let Some(total) = page.total {
                    println!(
                        "{}",
                        console::Style::new().dim().apply_to(format!(
                            "Page {} · {} shown · {total} total",
                            args.list.page,
                            page.items.len()
                        ))
                    );
                }
            }
        }
        DeploymentsCommand::Show { deployment_id, raw } => {
            let (deployment, statistics) = tokio::try_join!(
                api.deployment(&deployment_id),
                api.deployment_statistics(&deployment_id)
            )?;
            if raw {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "deployment": deployment,
                        "statistics": statistics,
                    }))?
                );
            } else {
                ui::deployment_details(&deployment, &statistics);
            }
        }
        DeploymentsCommand::Watch {
            deployment_id,
            interval,
        } => {
            tokio::select! {
                result = watch_deployment(
                    api,
                    &deployment_id,
                    Duration::from_secs(interval),
                    ui::deployment_dashboard,
                ) => {
                    result?;
                    ui::success("Deployment finished.");
                }
                _ = tokio::signal::ctrl_c() => {
                    println!();
                    ui::warning("Deployment watch stopped; the deployment is still running.");
                }
            }
        }
        DeploymentsCommand::Cancel { deployment_id, yes } => {
            let deployment = api.deployment(&deployment_id).await?;
            if deployment.is_finished() {
                ui::warning("This deployment is already finished and cannot be cancelled.");
                return Ok(());
            }
            if yes
                || confirm(&format!(
                    "Cancel deployment {} ({deployment_id})?",
                    deployment.name
                ))?
            {
                api.cancel_deployment(&deployment_id).await?;
                ui::success("Deployment cancellation requested.");
            }
        }
    }
    Ok(())
}

/// Follow a deployment until it finishes. Temporary errors are retried once the
/// first refresh has succeeded; devices left without the update are an error.
async fn watch_deployment(
    api: &MenderApi,
    deployment_id: &str,
    interval: Duration,
    render: impl Fn(&Deployment, &DeploymentStatistics) -> Result<()>,
) -> Result<()> {
    const MAX_CONSECUTIVE_ERRORS: usize = 5;
    let mut retries_left = 0;
    loop {
        // Statistics are read last so that they are final once the deployment is.
        let refresh = async {
            let deployment = api.deployment(deployment_id).await?;
            let statistics = api.deployment_statistics(deployment_id).await?;
            anyhow::Ok((deployment, statistics))
        };
        match refresh.await {
            Ok((deployment, statistics)) => {
                retries_left = MAX_CONSECUTIVE_ERRORS;
                render(&deployment, &statistics)?;
                if deployment.is_finished() {
                    return ensure_devices_updated(&statistics);
                }
            }
            Err(error) if retries_left > 0 && is_transient(&error) => {
                retries_left -= 1;
                ui::warning(format!("Refresh failed, retrying: {error:#}"));
            }
            Err(error) => return Err(error),
        }
        tokio::time::sleep(interval).await;
    }
}

fn ensure_devices_updated(statistics: &DeploymentStatistics) -> Result<()> {
    let DeploymentStatistics {
        failure,
        aborted,
        noartifact,
        ..
    } = statistics;
    if failure + aborted + noartifact > 0 {
        bail!(
            "deployment finished, but some devices were not updated: {failure} failed, {aborted} aborted, {noartifact} without a compatible artifact"
        );
    }
    Ok(())
}

async fn copy(api: &MenderApi, source: &str, destination: &str, yes: bool) -> Result<()> {
    match (parse_remote(source), parse_remote(destination)) {
        (None, Some((device_id, remote))) => {
            let device_name = api.display_name(device_id).await;
            if yes
                || confirm(&format!(
                    "Upload {source} to {device_name} ({device_id}):{remote}?"
                ))?
            {
                api.upload_file(device_id, PathBuf::from(source).as_path(), remote)
                    .await?;
                ui::success("File uploaded.");
            }
        }
        (Some((device_id, remote)), None) => {
            let device_name = api.display_name(device_id).await;
            if yes
                || confirm(&format!(
                    "Download {device_name} ({device_id}):{remote} to {destination}?"
                ))?
            {
                let path = api
                    .download_file(device_id, remote, PathBuf::from(destination).as_path())
                    .await?;
                ui::success(format!("File saved to {}.", path.display()));
            }
        }
        (Some(_), Some(_)) => bail!("copying between two devices is not supported"),
        (None, None) => bail!("the source or destination must use DEVICE_ID:PATH"),
    }
    Ok(())
}

fn parse_remote(value: &str) -> Option<(&str, &str)> {
    let (device, path) = value.split_once(':')?;
    // A single letter is a Windows drive (`C:\file`), never a Mender device ID.
    let is_drive = device.len() == 1 && device.as_bytes()[0].is_ascii_alphabetic();
    if device.is_empty() || path.is_empty() || is_drive {
        None
    } else {
        Some((device, path))
    }
}

fn confirm(prompt: &str) -> Result<bool> {
    if !io::stdin().is_terminal() {
        bail!("cannot request confirmation without a terminal; add --yes");
    }
    Ok(Confirm::with_theme(&ColorfulTheme::default())
        .with_prompt(prompt)
        .default(false)
        .interact()?)
}

fn completion(shell: CompletionShell) -> Result<()> {
    let shell = match shell {
        CompletionShell::Bash => Shell::Bash,
        CompletionShell::Zsh => Shell::Zsh,
        CompletionShell::Fish => Shell::Fish,
        CompletionShell::PowerShell => Shell::PowerShell,
        CompletionShell::Elvish => Shell::Elvish,
    };
    generate(shell, &mut Cli::command(), "menderctl", &mut io::stdout());
    Ok(())
}

fn init_logging(verbose: bool) {
    let filter = if verbose { "menderctl=debug" } else { "warn" };
    let _ = tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| filter.into()))
        .with_target(false)
        .try_init();
}

#[cfg(test)]
mod tests {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use super::*;

    const RUNNING: &str = r#"{"id":"d1","status":"inprogress"}"#;
    const FINISHED: &str = r#"{"id":"d1","status":"finished"}"#;

    /// Serve one response per connection; `None` drops the connection.
    async fn watch(responses: Vec<Option<(&'static str, &'static str)>>) -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            for response in responses {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buffer = [0_u8; 8192];
                let _ = socket.read(&mut buffer).await.unwrap();
                if let Some((status, body)) = response {
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                }
            }
        });
        let api = MenderApi::new(server, "token", false).unwrap();
        tokio::time::timeout(
            Duration::from_secs(20),
            watch_deployment(&api, "d1", Duration::from_millis(1), |_, _| Ok(())),
        )
        .await
        .expect("the watch did not end")
    }

    #[tokio::test]
    async fn watch_succeeds_when_every_device_is_updated() {
        watch(vec![
            Some(("200 OK", FINISHED)),
            Some(("200 OK", r#"{"success":2,"already-installed":1}"#)),
        ])
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn watch_fails_when_devices_were_not_updated() {
        let error = watch(vec![
            Some(("200 OK", FINISHED)),
            Some(("200 OK", r#"{"success":2,"failure":1,"aborted":1}"#)),
        ])
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("1 failed"), "{error}");
        assert!(error.contains("1 aborted"), "{error}");
    }

    #[tokio::test]
    async fn watch_survives_temporary_errors() {
        watch(vec![
            Some(("200 OK", RUNNING)),
            Some(("200 OK", "{}")),
            None,
            Some(("502 Bad Gateway", "")),
            Some(("200 OK", FINISHED)),
            Some(("200 OK", r#"{"success":1}"#)),
        ])
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn watch_stops_on_a_permanent_error() {
        let error = watch(vec![
            Some(("200 OK", RUNNING)),
            Some(("200 OK", "{}")),
            Some(("401 Unauthorized", "")),
            Some(("200 OK", FINISHED)),
            Some(("200 OK", "{}")),
        ])
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("401"), "{error}");
    }

    fn config_without_token(server: String) -> RuntimeConfig {
        RuntimeConfig {
            server,
            token: None,
            token_is_saved: true,
            token_path: std::env::temp_dir().join(format!("menderctl-{}", uuid::Uuid::new_v4())),
            skip_verify: false,
            login_username: Some("user".into()),
            login_password: Some("password".into()),
        }
    }

    #[tokio::test]
    async fn a_missing_token_triggers_a_login() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = config_without_token(format!("http://{}", listener.local_addr().unwrap()));
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0_u8; 8192];
            let read = socket.read(&mut buffer).await.unwrap();
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nnew-token\n",
                )
                .await
                .unwrap();
            String::from_utf8_lossy(&buffer[..read]).into_owned()
        });
        assert_eq!(authenticate(&config, true).await.unwrap(), "new-token");
        assert!(server.await.unwrap().contains("/useradm/auth/login"));
        assert_eq!(
            std::fs::read_to_string(&config.token_path).unwrap().trim(),
            "new-token"
        );
        std::fs::remove_file(&config.token_path).unwrap();
    }

    #[tokio::test]
    async fn a_missing_token_is_an_error_when_login_is_not_possible() {
        let config = config_without_token("http://127.0.0.1:1".into());
        let error = authenticate(&config, false).await.unwrap_err().to_string();
        assert!(error.contains("no token is available"), "{error}");
        assert!(!config.token_path.exists());
    }

    #[tokio::test]
    async fn an_existing_token_does_not_trigger_a_login() {
        let mut config = config_without_token("http://127.0.0.1:1".into());
        config.token = Some("existing".into());
        assert_eq!(authenticate(&config, true).await.unwrap(), "existing");
    }

    /// List devices with a stale token; return the result and the requests received.
    async fn list_with_a_stale_token(
        token_is_saved: bool,
        can_login: bool,
        responses: &'static [(&'static str, &'static str)],
    ) -> (Result<()>, Vec<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = config_without_token(format!("http://{}", listener.local_addr().unwrap()));
        config.token = Some("stale".into());
        config.token_is_saved = token_is_saved;
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let received = requests.clone();
        let server = tokio::spawn(async move {
            for (status, body) in responses {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buffer = [0_u8; 8192];
                let read = socket.read(&mut buffer).await.unwrap();
                let request = String::from_utf8_lossy(&buffer[..read]).to_lowercase();
                received.lock().unwrap().push(request);
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let result = with_token(&config, can_login, async |api, _| {
            api.list_devices_raw(1, 1).await.map(|_| ())
        })
        .await;
        server.abort();
        let _ = std::fs::remove_file(&config.token_path);
        let requests = requests.lock().unwrap().clone();
        (result, requests)
    }

    #[tokio::test]
    async fn a_rejected_saved_token_is_renewed_and_the_command_retried() {
        let (result, requests) = list_with_a_stale_token(
            true,
            true,
            &[
                ("401 Unauthorized", ""),
                ("200 OK", "renewed"),
                ("200 OK", "[]"),
            ],
        )
        .await;
        result.unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests[0].contains("bearer stale"));
        assert!(requests[1].contains("/useradm/auth/login"));
        assert!(requests[2].contains("bearer renewed"));
    }

    #[tokio::test]
    async fn a_rejected_token_is_renewed_only_once() {
        let (result, requests) = list_with_a_stale_token(
            true,
            true,
            &[
                ("401 Unauthorized", ""),
                ("200 OK", "renewed"),
                ("401 Unauthorized", ""),
            ],
        )
        .await;
        assert!(is_token_rejected(&result.unwrap_err()));
        assert_eq!(requests.len(), 3);
    }

    #[tokio::test]
    async fn a_rejected_token_is_not_renewed_when_given_explicitly_or_without_a_terminal() {
        for (token_is_saved, can_login) in [(false, true), (true, false)] {
            let (result, requests) =
                list_with_a_stale_token(token_is_saved, can_login, &[("401 Unauthorized", "")])
                    .await;
            assert!(is_token_rejected(&result.unwrap_err()));
            assert_eq!(requests.len(), 1);
        }
    }

    #[tokio::test]
    async fn missing_permissions_do_not_trigger_a_login() {
        let (result, requests) =
            list_with_a_stale_token(true, true, &[("403 Forbidden", "")]).await;
        assert!(result.unwrap_err().to_string().contains("403"));
        assert_eq!(requests.len(), 1);
    }

    #[test]
    fn windows_drive_paths_are_local() {
        assert_eq!(parse_remote(r"C:\temp\app.conf"), None);
        assert_eq!(parse_remote("d:/temp/app.conf"), None);
    }

    #[test]
    fn device_paths_are_remote() {
        assert_eq!(
            parse_remote("1234-abcd:/etc/app.conf"),
            Some(("1234-abcd", "/etc/app.conf"))
        );
    }
}
