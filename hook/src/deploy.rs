//! Un déploiement : lire la branche, poser ses fichiers, lancer `docker compose up`.
//!
//! Seuls les fichiers suivis par Git sont remplacés : un `.env` ou un dossier de données créés
//! dans le dossier de la stack restent en place.

use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

use crate::Settings;
use crate::hooks::Hook;
use crate::runs::{self, MAX_OUTPUT, Run, State, Step, Trigger};

const GIT_LIMIT: Duration = Duration::from_secs(5 * 60);
/// Une image construite sur un petit serveur peut être longue.
const COMPOSE_LIMIT: Duration = Duration::from_secs(60 * 60);
/// Entre deux copies de la sortie d'un déploiement en cours.
const REFRESH: Duration = Duration::from_secs(3);

/// Variables transmises : toute autre passerait avant celles du `.env` de la stack.
const PASSED: [&str; 14] = [
    "PATH",
    "HOME",
    "DOCKER_HOST",
    "DOCKER_CONFIG",
    "DOCKER_API_VERSION",
    "DOCKER_CERT_PATH",
    "DOCKER_TLS_VERIFY",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
];

/// Fin de la sortie d'une commande.
#[derive(Clone, Default)]
struct Tail(Arc<Mutex<Vec<u8>>>);

impl Tail {
    fn push(&self, bytes: &[u8]) {
        let mut tail = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        tail.extend_from_slice(bytes);
        let extra = tail.len().saturating_sub(MAX_OUTPUT);
        tail.drain(..extra);
    }

    fn text(&self) -> String {
        let tail = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&tail)
            .trim_start_matches('\u{fffd}')
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .chars()
            .filter(|c| *c == '\n' || !c.is_control())
            .collect()
    }

    async fn follow(self, mut source: impl AsyncRead + Unpin) {
        let mut buffer = [0u8; 4096];
        while let Ok(count @ 1..) = source.read(&mut buffer).await {
            self.push(&buffer[..count]);
        }
    }
}

fn command(program: &Path, folder: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .current_dir(folder)
        .env_clear()
        .envs(
            PASSED
                .iter()
                .filter_map(|n| Some((n, std::env::var_os(n)?))),
        )
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Un délai dépassé arrête aussi les programmes lancés par celui-ci.
        .process_group(0)
        .kill_on_drop(true);
    command
}

/// Lance une commande jusqu'à sa fin ; `seen` reçoit la sortie de temps en temps.
async fn run(
    mut command: Command,
    limit: Duration,
    mut seen: impl FnMut(String),
) -> (bool, String) {
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            let program = command.as_std().get_program().to_string_lossy();
            return (false, format!("{program}: {e}"));
        }
    };
    let tail = Tail::default();
    let group = child.id();
    let (out, err) = (child.stdout.take(), child.stderr.take());
    let end = async {
        let read = |source| {
            let tail = tail.clone();
            async move { tail.follow(source).await }
        };
        let read_err = |source| {
            let tail = tail.clone();
            async move { tail.follow(source).await }
        };
        if let (Some(out), Some(err)) = (out, err) {
            tokio::join!(read(out), read_err(err));
        }
        child.wait().await.is_ok_and(|status| status.success())
    };
    tokio::pin!(end);
    let stop = Instant::now() + limit;
    let mut last = String::new();
    loop {
        match tokio::time::timeout(REFRESH, &mut end).await {
            Ok(success) => return (success, tail.text()),
            Err(_) if Instant::now() >= stop => {
                if let Some(group) = group {
                    let _ = Command::new("kill")
                        .args(["-KILL", "--", &format!("-{group}")])
                        .stdin(Stdio::null())
                        .status()
                        .await;
                }
                let text = tail.text();
                return (
                    false,
                    format!("{text}\nstopped after {} minutes", limit.as_secs() / 60),
                );
            }
            Err(_) => {
                let text = tail.text();
                if text != last {
                    seen(text.clone());
                    last = text;
                }
            }
        }
    }
}

async fn git(settings: &Settings, folder: &Path, args: &[&str]) -> Result<String, String> {
    let mut command = command(Path::new("git"), folder);
    command
        // Le dossier peut appartenir à un autre utilisateur du serveur.
        .args(["-c", "safe.directory=*", "-c", "advice.detachedHead=false"])
        .args(args)
        .env("GIT_ALLOW_PROTOCOL", &settings.protocols)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        // Dépôt privé ou absent : une erreur, jamais une question.
        .env("GIT_TERMINAL_PROMPT", "0");
    match run(command, GIT_LIMIT, |_| {}).await {
        (true, output) => Ok(output.trim().to_owned()),
        (false, output) => Err(output),
    }
}

/// Lit la branche ; rend son dernier commit et la première ligne de son message.
async fn fetch(
    settings: &Settings,
    hook: &Hook,
    folder: &Path,
) -> Result<(String, String), String> {
    std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
    if !folder.join(".git").exists() {
        git(settings, folder, &["init", "-q"]).await?;
    }
    let branch = format!("refs/heads/{}", hook.branch);
    let fetch = ["fetch", "-q", "--depth", "1", "--no-tags", "--force", "--"];
    let args: Vec<&str> = fetch
        .into_iter()
        .chain([hook.repo.as_str(), &branch])
        .collect();
    git(settings, folder, &args).await?;
    let commit = git(settings, folder, &["rev-parse", "FETCH_HEAD"]).await?;
    let subject = git(
        settings,
        folder,
        &["log", "-1", "--format=%s", "FETCH_HEAD"],
    )
    .await?;
    Ok((commit, subject.chars().take(200).collect()))
}

fn compose(settings: &Settings, hook: &Hook, folder: &Path) -> Command {
    let mut command = command(&settings.docker, folder);
    command.args(["compose", "-p", &hook.project]);
    for file in &hook.files {
        command.args(["-f", file]);
    }
    command.args(["up", "-d", "--remove-orphans"]);
    if hook.build {
        command.arg("--build");
    }
    if hook.pull {
        command.args(["--pull", "always"]);
    }
    command
}

/// Ce commit est déjà en place : rien à faire. Une vérification régulière ne réessaie pas sans
/// fin un commit qui échoue ; un nouveau webhook, si.
fn is_done(settings: &Settings, hook: &Hook, by: Trigger, commit: &str) -> bool {
    let runs = runs::load(settings, &hook.project);
    let last = runs.iter().find(|run| !run.commit.is_empty());
    last.is_some_and(|last| {
        last.commit == commit
            && match by {
                Trigger::Manual => false,
                Trigger::Push => last.state == State::Done,
                Trigger::Check => last.state != State::Interrupted,
            }
    })
}

/// Déploie la stack. `None` : le dépôt n'a pas changé.
pub async fn deploy(settings: &Settings, hook: &Hook, by: Trigger) -> Option<Run> {
    let started = Instant::now();
    let mut run_now = Run::new(by);
    if by == Trigger::Manual {
        runs::save(settings, &hook.project, &run_now);
    }
    let finish = |mut run: Run, state, output| {
        run.state = state;
        run.output = output;
        run.seconds = started.elapsed().as_secs();
        runs::save(settings, &hook.project, &run);
        Some(run)
    };
    let folder = settings.checkout(&hook.project);
    match fetch(settings, hook, &folder).await {
        Ok((commit, _)) if is_done(settings, hook, by, &commit) => return None,
        Ok((commit, subject)) => {
            run_now.commit = commit;
            run_now.subject = subject;
        }
        Err(output) => return finish(run_now, State::Failed, output),
    }
    let checkout = ["checkout", "-q", "--force", "--detach", "FETCH_HEAD"];
    if let Err(output) = git(settings, &folder, &checkout).await {
        return finish(run_now, State::Failed, output);
    }
    run_now.step = Step::Compose;
    runs::save(settings, &hook.project, &run_now);
    let command = compose(settings, hook, &folder);
    let live = run_now.clone();
    let (done, output) = run(command, COMPOSE_LIMIT, |output| {
        let run = Run {
            output,
            seconds: started.elapsed().as_secs(),
            ..live.clone()
        };
        runs::save(settings, &hook.project, &run);
    })
    .await;
    let state = if done { State::Done } else { State::Failed };
    finish(run_now, state, output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_output_is_bounded_and_plain() {
        let tail = Tail::default();
        tail.push(b"a\r\nb\rc\x1b[0m\n");
        assert_eq!(tail.text(), "a\nb\nc[0m\n");
        for _ in 0..10_000 {
            tail.push("é".as_bytes());
        }
        assert!(tail.text().len() <= MAX_OUTPUT);
        assert!(!tail.text().contains('\u{fffd}'));
    }

    #[tokio::test]
    async fn a_command_past_its_limit_is_stopped_with_its_children() {
        let mut slow = command(Path::new("sh"), Path::new("/"));
        slow.args(["-c", "echo début; sleep 300 & wait"]);
        let started = Instant::now();
        let (done, output) = run(slow, Duration::from_millis(1), |_| {}).await;
        assert!(!done);
        assert!(output.contains("début") && output.contains("stopped after"));
        assert!(started.elapsed() < Duration::from_secs(30));
        let missing = command(Path::new("/nonexistent/x"), Path::new("/"));
        assert!(!run(missing, GIT_LIMIT, |_| {}).await.0);
    }
}
