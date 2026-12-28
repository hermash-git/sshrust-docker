//! Un déploiement : lire la branche, poser ses fichiers, lancer `docker compose up`.
//!
//! Seuls les fichiers suivis par Git sont remplacés : un `.env` ou un dossier de données créés
//! dans le dossier de la stack restent en place.
//!
//! Une stack sans dépôt garde ses fichiers où ils sont : ses images sont téléchargées à nouveau
//! et ses services en marche recréés si elles ont changé.

use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

use crate::hooks::{Hook, Problem};
use crate::runs::{self, MAX_OUTPUT, Run, State, Step, Trigger};
use crate::{Settings, keys};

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

async fn git(
    settings: &Settings,
    hook: &Hook,
    folder: &Path,
    args: &[&str],
) -> Result<String, String> {
    let mut command = command(Path::new("git"), folder);
    if hook.is_ssh() {
        command.env(
            "GIT_SSH_COMMAND",
            keys::ssh_command(settings, &hook.project),
        );
    }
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
        git(settings, hook, folder, &["init", "-q"]).await?;
    }
    let branch = format!("refs/heads/{}", hook.branch);
    let fetch = ["fetch", "-q", "--depth", "1", "--no-tags", "--force", "--"];
    let args: Vec<&str> = fetch
        .into_iter()
        .chain([hook.repo.as_str(), &branch])
        .collect();
    git(settings, hook, folder, &args).await?;
    let commit = git(settings, hook, folder, &["rev-parse", "FETCH_HEAD"]).await?;
    let subject = git(
        settings,
        hook,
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

/// `docker run` d'un conteneur qui voit les dossiers de ces fichiers, en lecture seule et au même
/// chemin : Compose y retrouve les noms et les dossiers relatifs du serveur. Un dossier absent
/// est une erreur, jamais créé.
fn helper(files: &[String], image: &str, program: &str) -> Vec<String> {
    let mut folders: Vec<&str> = Vec::new();
    for file in files {
        let folder = file.rsplit_once('/').map_or("", |(folder, _)| folder);
        if !folder.is_empty() && !folders.contains(&folder) {
            folders.push(folder);
        }
    }
    let mut args: Vec<String> = ["run", "--rm", "--network", "none"]
        .map(str::to_owned)
        .into();
    args.extend(["--security-opt".into(), "label=disable".into()]);
    let socket = "/var/run/docker.sock";
    args.extend([
        "--mount".into(),
        format!("type=bind,src={socket},dst={socket}"),
    ]);
    for folder in &folders {
        let mount = format!("type=bind,src={folder},dst={folder},readonly");
        args.extend(["--mount".into(), mount]);
    }
    if let Some(first) = folders.first() {
        args.extend(["--workdir".into(), (*first).to_owned()]);
    }
    args.extend(["--entrypoint".into(), program.into(), image.into()]);
    args
}

/// Ces fichiers sont-ils sur le serveur ? Un outil en conteneur peut avoir donné à Docker des
/// chemins qui n'existent que chez lui.
pub fn find_files(settings: &Settings, files: &[String]) -> Result<(), Problem> {
    let script = "for f; do [ -r \"$f\" ] || { echo \"$f\"; exit 1; }; done";
    let done = std::process::Command::new(&settings.docker)
        .args(helper(files, &settings.image, "sh"))
        .args(["-c", script, "sh"])
        .args(files)
        .stdin(Stdio::null())
        .output()?;
    if done.status.success() {
        return Ok(());
    }
    let said = [done.stdout, done.stderr].concat();
    let said = String::from_utf8_lossy(&said);
    Err(Problem::Missing(said.trim().chars().take(300).collect()))
}

/// Services en marche de la stack, avec leur conteneur.
async fn running(settings: &Settings, project: &str) -> Result<Vec<(String, String)>, String> {
    let mut command = command(&settings.docker, &settings.dir);
    let of_project = format!("label=com.docker.compose.project={project}");
    command.args(["ps", "--filter", &of_project]);
    // Pas les conteneurs lancés à la main par `docker compose run`.
    command.args(["--filter", "label=com.docker.compose.oneoff=False"]);
    let format = "{{.ID}} {{.Label \"com.docker.compose.service\"}}";
    command.args(["--format", format]);
    let (done, output) = run(command, GIT_LIMIT, |_| {}).await;
    if !done {
        return Err(output);
    }
    let is_service = |name: &str| {
        name.starts_with(|c: char| c.is_ascii_alphanumeric())
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
    };
    let mut found: Vec<(String, String)> = output
        .lines()
        .filter_map(|line| line.split_once(' '))
        .filter(|(id, service)| {
            id.len() >= 12 && id.bytes().all(|b| b.is_ascii_hexdigit()) && is_service(service)
        })
        .map(|(id, service)| (service.to_owned(), id.to_owned()))
        .collect();
    found.sort();
    Ok(found)
}

/// Télécharge les images des services en marche et recrée ceux dont l'image a changé. Un service
/// arrêté le reste. Une vérification régulière qui ne change rien n'est pas notée.
async fn update(settings: &Settings, hook: &Hook, by: Trigger) -> Option<Run> {
    let started = Instant::now();
    let mut run_now = Run::new(by);
    run_now.step = Step::Pull;
    let finish = |mut run: Run, state, output| {
        run.state = state;
        run.output = output;
        run.seconds = started.elapsed().as_secs();
        runs::save(settings, &hook.project, &run);
        Some(run)
    };
    if by != Trigger::Check {
        runs::save(settings, &hook.project, &run_now);
    }
    let before = match running(settings, &hook.project).await {
        Ok(before) if !before.is_empty() => before,
        // Arrêtée exprès : une vérification ne la relance pas.
        Ok(_) if by == Trigger::Check => return None,
        Ok(_) => {
            let output = "no service of this stack is running: start it first".into();
            return finish(run_now, State::Failed, output);
        }
        Err(output) => return finish(run_now, State::Failed, output),
    };
    let mut services: Vec<&str> = before.iter().map(|(service, _)| service.as_str()).collect();
    services.dedup();
    let compose = |words: &[&str]| {
        let mut command = command(&settings.docker, &settings.dir);
        command.args(helper(&hook.files, &settings.image, "docker"));
        command.args(["compose", "-p", &hook.project]);
        for file in &hook.files {
            command.args(["-f", file]);
        }
        command.args(words).args(&services);
        command
    };
    let mut all = String::new();
    let steps: [(Step, &[&str]); 2] = [
        (Step::Pull, &["pull", "--ignore-buildable"]),
        (Step::Compose, &["up", "-d", "--no-deps"]),
    ];
    for (step, words) in steps {
        run_now.step = step;
        run_now.output.clone_from(&all);
        if by != Trigger::Check {
            runs::save(settings, &hook.project, &run_now);
        }
        let live = run_now.clone();
        let (done, output) = run(compose(words), COMPOSE_LIMIT, |output| {
            let run = Run {
                output: format!("{}{output}", live.output),
                seconds: started.elapsed().as_secs(),
                ..live.clone()
            };
            if by != Trigger::Check {
                runs::save(settings, &hook.project, &run);
            }
        })
        .await;
        all.push_str(&output);
        if !done {
            return finish(run_now, State::Failed, all);
        }
    }
    let after = running(settings, &hook.project).await;
    if by == Trigger::Check && after.is_ok_and(|after| after == before) {
        return None;
    }
    finish(run_now, State::Done, all)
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

/// Déploie la stack. `None` : rien n'a changé.
pub async fn deploy(settings: &Settings, hook: &Hook, by: Trigger) -> Option<Run> {
    if hook.images {
        return update(settings, hook, by).await;
    }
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
    if let Err(output) = git(settings, hook, &folder, &checkout).await {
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
