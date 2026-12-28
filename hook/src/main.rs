use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use roselet_hook::hooks::{self, Problem, Wanted};
use roselet_hook::runs::{self, Trigger};
use roselet_hook::{Settings, deploy, keys, server};
use serde_json::{Value, json};

const HELP: &str = "\
roselet-hook: redeploys Docker Compose stacks from Git, or updates their images, on a
webhook or on a regular check

  roselet-hook serve           start the server
  roselet-hook set             link a stack; settings in JSON in ROSELET_HOOK_INPUT, else on stdin
  roselet-hook list            linked stacks and their last deployment
  roselet-hook runs <stack>    its deployments, with their output
  roselet-hook deploy <stack>  deploy now
  roselet-hook secret <stack>  make a new webhook secret, shown once
  roselet-hook remove <stack>  forget the link; the stack keeps running
  roselet-hook health          check that the server answers

  ROSELET_HOOK_DIR     its folder, at the SAME path on the server and in the container
                       (default: /opt/roselet-hook)
  ROSELET_HOOK_LISTEN  address and port (default: 0.0.0.0:8480)
  ROSELET_HOOK_IMAGE   image holding this program, for the stacks without a repository

Settings: {\"project\", \"repo\", \"branch\", \"files\": [], \"every\": minutes, \"build\", \"pull\", \"env\"}
  repo: https://… or, for a private one, git@…: the answer then holds the key to add to it
  without a repository: \"images\": true, and the full paths of the compose files on the server
Answers are JSON. The server speaks plain HTTP: put it behind HTTPS.
";

fn settings() -> Settings {
    let dir = std::env::var_os("ROSELET_HOOK_DIR").filter(|dir| !dir.is_empty());
    let mut settings = Settings::new(dir.map_or_else(|| "/opt/roselet-hook".into(), PathBuf::from));
    if let Ok(image) = std::env::var("ROSELET_HOOK_IMAGE") {
        settings.image = image;
    }
    settings
}

fn listen() -> Result<SocketAddr, String> {
    let text = std::env::var("ROSELET_HOOK_LISTEN").unwrap_or_else(|_| "0.0.0.0:8480".into());
    text.parse()
        .map_err(|_| format!("ROSELET_HOOK_LISTEN: '{text}' is not an address and port"))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let answer = match args[..] {
        ["serve"] => return finish(serve()),
        ["health"] => return finish(health()),
        ["set"] => set(),
        ["list"] => list(),
        ["runs", project] => known(project).map(|()| {
            json!({
                "waiting": runs::is_waiting(&settings(), project),
                "runs": runs::load(&settings(), project),
            })
        }),
        ["deploy", project] => known(project).and_then(|()| {
            runs::ask(&settings(), project, Trigger::Manual)?;
            Ok(json!({}))
        }),
        ["secret", project] => {
            hooks::renew(&settings(), project).map(|secret| json!({ "secret": secret }))
        }
        ["remove", project] => hooks::remove(&settings(), project)
            .map(|()| json!({ "folder": settings().checkout(project) })),
        ["-V" | "--version"] => {
            println!("roselet-hook {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        [] | ["help" | "-h" | "--help"] => {
            print!("{HELP}");
            return ExitCode::SUCCESS;
        }
        _ => {
            eprint!("{HELP}");
            return ExitCode::from(2);
        }
    };
    match answer {
        Ok(value) => {
            println!("{value}");
            ExitCode::SUCCESS
        }
        Err(problem) => {
            println!(
                "{}",
                json!({ "error": problem.code(), "detail": problem.to_string() })
            );
            ExitCode::FAILURE
        }
    }
}

fn finish(result: Result<(), String>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("roselet-hook: {e}");
            ExitCode::FAILURE
        }
    }
}

fn known(project: &str) -> Result<(), Problem> {
    let hooks = hooks::load(&settings())?;
    let found = hooks.iter().any(|hook| hook.project == project);
    found.then_some(()).ok_or(Problem::Unknown)
}

fn set() -> Result<Value, Problem> {
    let input = match std::env::var("ROSELET_HOOK_INPUT") {
        Ok(input) => input,
        Err(_) => std::io::read_to_string(std::io::stdin().take(256 * 1024))?,
    };
    // Pas de détail de la lecture : le texte peut contenir le `.env`.
    let wanted: Wanted = serde_json::from_str(&input)
        .map_err(|_| Problem::Storage("the settings are not the expected JSON".into()))?;
    hooks::check(&wanted)?;
    let settings = settings();
    if wanted.images {
        deploy::find_files(&settings, &wanted.files)?;
    }
    let project = wanted.project.clone();
    let secret = hooks::set(&settings, wanted)?;
    Ok(json!({ "secret": secret, "key": keys::public(&settings, &project) }))
}

fn list() -> Result<Value, Problem> {
    let settings = settings();
    let stacks: Vec<Value> = hooks::load(&settings)?
        .iter()
        .map(|hook| {
            let last = runs::load(&settings, &hook.project).into_iter().next();
            json!({
                "project": hook.project,
                "repo": hook.repo,
                "branch": hook.branch,
                "files": hook.files,
                "every": hook.every,
                "build": hook.build,
                "pull": hook.pull,
                "images": hook.images,
                "key": keys::public(&settings, &hook.project),
                "waiting": runs::is_waiting(&settings, &hook.project),
                "seen": runs::seen(&settings, &hook.project),
                "last": last.map(|run| runs::Run { output: String::new(), ..run }),
            })
        })
        .collect();
    Ok(json!({ "version": env!("CARGO_PKG_VERSION"), "dir": settings.dir, "stacks": stacks }))
}

#[tokio::main(flavor = "current_thread")]
async fn serve() -> Result<(), String> {
    let settings = settings();
    if !settings.dir.is_absolute() {
        return Err("ROSELET_HOOK_DIR must be an absolute path".into());
    }
    std::fs::create_dir_all(&settings.dir)
        .map_err(|e| format!("{}: {e}", settings.dir.display()))?;
    let address = listen()?;
    let listener = tokio::net::TcpListener::bind(address)
        .await
        .map_err(|e| format!("{address}: {e}"))?;
    println!("roselet-hook listens on {address}");
    server::serve(settings, listener, stopped())
        .await
        .map_err(|e| e.to_string())
}

/// `docker stop` (SIGTERM) ou Ctrl+C.
async fn stopped() {
    let terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate());
    let Ok(mut terminate) = terminate else {
        return std::future::pending().await;
    };
    tokio::select! {
        _ = terminate.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}

fn health() -> Result<(), String> {
    let mut address = listen()?;
    if address.ip().is_unspecified() {
        address.set_ip(std::net::Ipv4Addr::LOCALHOST.into());
    }
    let limit = Duration::from_secs(3);
    let check = || -> std::io::Result<String> {
        let mut stream = TcpStream::connect_timeout(&address, limit)?;
        stream.set_read_timeout(Some(limit))?;
        stream.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
        let mut answer = String::new();
        stream.take(1024).read_to_string(&mut answer)?;
        Ok(answer)
    };
    let answer = check().map_err(|e| e.to_string())?;
    let good = answer.starts_with("HTTP/1.1 200");
    good.then_some(()).ok_or_else(|| "unexpected answer".into())
}
