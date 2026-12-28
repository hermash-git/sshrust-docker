//! Serveur HTTP (à mettre derrière HTTPS) et file des déploiements, faits un par un.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::serve::Listener;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Sleep;

use crate::hooks::Hook;
use crate::runs::{self, Trigger};
use crate::{Settings, deploy, hooks, signature};

/// Un envoi de très nombreux commits tient dedans.
const MAX_BODY: usize = 5 * 1024 * 1024;
/// Corps lus en même temps.
const MAX_AT_ONCE: usize = 4;
const BODY_LIMIT: Duration = Duration::from_secs(10);
/// Connexions ouvertes en même temps, et durée de chacune : un appel de webhook est bref.
const MAX_CONNECTIONS: usize = 64;
const CONNECTION_LIMIT: Duration = Duration::from_secs(30);
const PAUSE: Duration = Duration::from_secs(1);
/// Un refus au plus par minute dans le journal : n'importe qui peut appeler cette adresse.
const QUIET: Duration = Duration::from_secs(60);

struct Shared {
    settings: Settings,
    reading: Semaphore,
    refused: Mutex<Option<Instant>>,
}

impl Shared {
    fn refuse(&self, reason: &str) {
        let mut last = self.refused.lock().unwrap_or_else(PoisonError::into_inner);
        if last.is_none_or(|at| at.elapsed() >= QUIET) {
            *last = Some(Instant::now());
            eprintln!("webhook refused: {reason}");
        }
    }
}

/// Connexions comptées et de durée limitée : axum attendrait sans fin un appel jamais terminé.
struct Doors {
    listener: TcpListener,
    free: Arc<Semaphore>,
}

struct Visit {
    stream: TcpStream,
    end: Pin<Box<Sleep>>,
    _place: Option<OwnedSemaphorePermit>,
}

impl Listener for Doors {
    type Io = Visit;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Visit, SocketAddr) {
        let place = self.free.clone().acquire_owned().await.ok();
        let (stream, address) = Listener::accept(&mut self.listener).await;
        let visit = Visit {
            stream,
            end: Box::pin(tokio::time::sleep(CONNECTION_LIMIT)),
            _place: place,
        };
        (visit, address)
    }

    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.listener.local_addr()
    }
}

impl AsyncRead for Visit {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.end.as_mut().poll(context).is_ready() {
            return Poll::Ready(Err(std::io::ErrorKind::TimedOut.into()));
        }
        Pin::new(&mut self.stream).poll_read(context, buffer)
    }
}

impl AsyncWrite for Visit {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(context, bytes)
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(context)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(context)
    }
}

/// Ce qui prouve que l'appel vient de quelqu'un qui connaît le secret d'une stack.
enum Proof {
    /// GitHub, Gitea, Forgejo : le corps est signé.
    Signature(Vec<u8>),
    /// GitLab : le secret dans un en-tête.
    GitLab(String),
    /// Appel simple, pour une stack sans dépôt : `Authorization: Bearer …` ou `?key=…`, car un
    /// registre ne sait souvent appeler qu'une adresse.
    Key(String),
}

impl Proof {
    fn of(headers: &HeaderMap, query: Option<&str>) -> Option<Self> {
        if let Some(signature) = text(headers, "x-hub-signature-256") {
            return signature::parse(signature).map(Self::Signature);
        }
        if let Some(token) = text(headers, "x-gitlab-token") {
            return Some(Self::GitLab(token.to_owned()));
        }
        let bearer = text(headers, "authorization").and_then(|a| a.strip_prefix("Bearer "));
        if let Some(key) = bearer {
            return Some(Self::Key(key.trim().to_owned()));
        }
        let (_, key) = form_urlencoded::parse(query?.as_bytes()).find(|(name, _)| name == "key")?;
        Some(Self::Key(key.into_owned()))
    }

    fn stack<'a>(&self, known: &'a [Hook], body: &[u8]) -> Option<&'a Hook> {
        match self {
            Self::Signature(signature) => signature::signer(known, signature, body),
            Self::GitLab(token) => signature::owner(known, token),
            // Une clé dans une adresse finit dans des journaux : elle ne déploie jamais un dépôt.
            Self::Key(key) => signature::owner(known, key).filter(|hook| hook.images),
        }
    }
}

type Reply = (StatusCode, &'static str);

const REFUSED: Reply = (StatusCode::FORBIDDEN, "refused\n");

pub fn router(settings: Settings) -> Router {
    Router::new().fallback(answer).with_state(Arc::new(Shared {
        settings,
        reading: Semaphore::new(MAX_AT_ONCE),
        refused: Mutex::new(None),
    }))
}

/// Tous les chemins se valent : un proxy peut en ajouter ou en retirer.
async fn answer(State(shared): State<Arc<Shared>>, request: Request<Body>) -> Reply {
    if *request.method() != Method::POST {
        return (StatusCode::OK, "roselet-hook\n");
    }
    receive(&shared, request).await
}

async fn receive(shared: &Arc<Shared>, request: Request<Body>) -> Reply {
    let (parts, body) = request.into_parts();
    let header = |name: &str| text(&parts.headers, name);
    let Some(proof) = Proof::of(&parts.headers, parts.uri.query()) else {
        shared.refuse("no signature");
        return REFUSED;
    };
    let event = match &proof {
        Proof::GitLab(_) => header("x-gitlab-event"),
        _ => header("x-github-event"),
    };
    let event = event.unwrap_or_default().to_owned();
    let Ok(_turn) = shared.reading.try_acquire() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "busy\n");
    };
    let read = tokio::time::timeout(BODY_LIMIT, axum::body::to_bytes(body, MAX_BODY));
    let Ok(Ok(body)) = read.await else {
        return (StatusCode::PAYLOAD_TOO_LARGE, "too large or too slow\n");
    };
    let shared = shared.clone();
    // Lecture de fichiers et calcul : hors du fil qui répond aux autres.
    tokio::task::spawn_blocking(move || accept(&shared, &proof, &event, &body))
        .await
        .unwrap_or((StatusCode::INTERNAL_SERVER_ERROR, "error\n"))
}

fn text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok()
}

fn accept(shared: &Shared, proof: &Proof, event: &str, body: &[u8]) -> Reply {
    let settings = &shared.settings;
    let known = match hooks::load(settings) {
        Ok(known) => known,
        Err(e) => {
            eprintln!("{e}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "error\n");
        }
    };
    let Some(signer) = proof.stack(&known, body) else {
        shared.refuse("wrong secret");
        return REFUSED;
    };
    runs::saw(settings, &signer.project);
    if signer.images && event != "ping" {
        // Image publiée, fin d'une construction… : peu importe qui appelle et pourquoi.
        return match runs::ask(settings, &signer.project, Trigger::Push) {
            Ok(()) => (StatusCode::ACCEPTED, "updating\n"),
            Err(e) => {
                eprintln!("{}: {e}", signer.project);
                (StatusCode::INTERNAL_SERVER_ERROR, "error\n")
            }
        };
    }
    if !matches!(event, "push" | "Push Hook") {
        return (StatusCode::OK, "ok\n");
    }
    let Some(branch) = signature::pushed_branch(body) else {
        return (StatusCode::OK, "ignored\n");
    };
    // Un dépôt n'a besoin que d'un webhook, même s'il porte plusieurs stacks.
    let mut asked = false;
    for hook in &known {
        if !hook.same_repo(signer) || hook.branch != branch {
            continue;
        }
        if let Err(e) = runs::ask(settings, &hook.project, Trigger::Push) {
            eprintln!("{}: {e}", hook.project);
            return (StatusCode::INTERNAL_SERVER_ERROR, "error\n");
        }
        asked = true;
    }
    if asked {
        (StatusCode::ACCEPTED, "deploying\n")
    } else {
        (StatusCode::OK, "another branch\n")
    }
}

/// Fait les déploiements demandés et regarde les dépôts à surveiller.
pub async fn work(settings: Settings) {
    let mut checked: HashMap<String, Instant> = HashMap::new();
    for hook in hooks::load(&settings).unwrap_or_default() {
        runs::interrupt(&settings, &hook.project);
    }
    loop {
        tokio::time::sleep(PAUSE).await;
        let Ok(known) = hooks::load(&settings) else {
            continue;
        };
        for hook in known.iter().filter(|hook| hook.every > 0) {
            let every = Duration::from_secs(u64::from(hook.every) * 60);
            let last = checked
                .entry(hook.project.clone())
                .or_insert_with(Instant::now);
            if last.elapsed() >= every {
                *last = Instant::now();
                if let Err(e) = runs::ask(&settings, &hook.project, Trigger::Check) {
                    eprintln!("{}: {e}", hook.project);
                }
            }
        }
        let Some((project, by)) = runs::take(&settings) else {
            continue;
        };
        let Some(hook) = known.iter().find(|hook| hook.project == project) else {
            continue;
        };
        if let Some(run) = deploy::deploy(&settings, hook, by).await {
            let commit = run.commit.get(..12).unwrap_or("-");
            println!("{project}: {commit} {:?} in {} s", run.state, run.seconds);
        }
    }
}

/// Répond jusqu'à `stop`. Un déploiement en cours est alors abandonné, et noté au démarrage
/// suivant.
pub async fn serve(
    settings: Settings,
    listener: TcpListener,
    stop: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let app = router(settings.clone());
    let doors = Doors {
        listener,
        free: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
    };
    tokio::select! {
        result = async { axum::serve(doors, app).with_graceful_shutdown(stop).await } => result,
        () = work(settings) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn an_unfinished_call_does_not_hold_its_place() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let free = Arc::new(Semaphore::new(1));
        let mut doors = Doors {
            listener,
            free: free.clone(),
        };
        let mut client = TcpStream::connect(address).await.unwrap();
        client.write_all(b"POST / HT").await.unwrap();
        let (mut visit, _) = Listener::accept(&mut doors).await;
        assert_eq!(free.available_permits(), 0);
        visit.end = Box::pin(tokio::time::sleep(Duration::from_millis(50)));
        let mut text = Vec::new();
        let error = visit.read_to_end(&mut text).await.unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert_eq!(text, b"POST / HT");
        drop(visit);
        assert_eq!(free.available_permits(), 1);
    }
}
