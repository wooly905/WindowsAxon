use std::{env, io};
use tokio::sync::watch;

#[cfg(windows)]
mod service;

type Failure = Box<dyn std::error::Error>;

fn main() -> Result<(), Failure> {
    #[cfg(windows)]
    if env::args().any(|arg| arg == "--service") {
        return service::dispatch();
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let (stop, stopped) = watch::channel(false);
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            let _ = stop.send(true);
        });
        run(stopped, || Ok(())).await
    })
}

async fn shutdown(mut stopped: watch::Receiver<bool>) {
    let _ = stopped.wait_for(|value| *value).await;
}

async fn run(
    stopped: watch::Receiver<bool>,
    ready: impl FnOnce() -> Result<(), Failure>,
) -> Result<(), Failure> {
    let exe = env::current_exe()?;
    let config = match std::fs::read_to_string(exe.with_file_name("appsettings.json")) {
        Ok(text) => serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}'))?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => serde_json::Value::Null,
        Err(error) => return Err(error.into()),
    };
    let hub = &config["Hub"];
    let mut args = env::args().skip(1);
    let mut listen = env::var("AXON_HUB_LISTEN").unwrap_or_else(|_| "127.0.0.1:5250".into());
    let mut known_nodes = env::var_os("Hub__KnownNodesPath")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            hub["KnownNodesPath"]
                .as_str()
                .map(|name| exe.with_file_name(name))
        });
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--listen" => {
                listen = args.next().ok_or(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "--listen needs an address.",
                ))?
            }
            "--known-nodes" => {
                known_nodes = Some(
                    args.next()
                        .ok_or(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "--known-nodes needs a path.",
                        ))?
                        .into(),
                );
            }
            "--service" => {}
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("Unknown option '{arg}'."),
                )
                .into());
            }
        }
    }
    let token = env::var("Hub__Token")
        .ok()
        .or_else(|| hub["Token"].as_str().map(str::to_owned))
        .filter(|token| !token.trim().is_empty())
        .or_else(|| env::var("WINDOWSAXON_HUB_TOKEN").ok());
    let listener = tokio::net::TcpListener::bind(listen).await?;
    let known_nodes = match known_nodes {
        Some(path) => path,
        None => exe.with_file_name("known-nodes.json"),
    };
    let files = env::var("Hub__Files__Enabled")
        .map_or_else(
            |_| hub["Files"]["Enabled"].as_bool().unwrap_or(true),
            |value| !value.eq_ignore_ascii_case("false"),
        )
        .then(|| {
            env::var_os("Hub__Files__Path")
                .map(std::path::PathBuf::from)
                .or_else(|| {
                    hub["Files"]["Path"]
                        .as_str()
                        .map(|name| exe.with_file_name(name))
                })
                .unwrap_or_else(|| known_nodes.with_file_name("hub-files"))
        });
    let (router, admin) = octopus_hub::persistent_routers(token, known_nodes, files)?;
    let ui_port = match env::var("Hub__UiPort") {
        Ok(port) => Some(port.parse()?),
        Err(_) => hub["UiPort"].as_u64().map(u16::try_from).transpose()?,
    };
    let ui = if let Some(port) = ui_port {
        let ui = tokio::net::TcpListener::bind((listener.local_addr()?.ip(), port)).await?;
        println!("Administration listening on {}", ui.local_addr()?);
        Some(ui)
    } else {
        None
    };
    ready()?;
    println!("Listening on {}", listener.local_addr()?);
    let run = async {
        let mesh = axum::serve(listener, router).with_graceful_shutdown(shutdown(stopped.clone()));
        if let Some(ui) = ui {
            let admin = axum::serve(ui, admin).with_graceful_shutdown(shutdown(stopped.clone()));
            tokio::try_join!(async { mesh.await }, async { admin.await })?;
        } else {
            mesh.await?;
        }
        Ok::<(), io::Error>(())
    };
    tokio::pin!(run);
    tokio::select! {
        result = &mut run => result?,
        _ = shutdown(stopped.clone()) => {
            tokio::time::timeout(std::time::Duration::from_secs(5), run).await.unwrap_or(Ok(()))?;
        }
    }
    Ok(())
}
