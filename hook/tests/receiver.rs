//! De l'appel signé au `docker compose up`, avec de vrais dépôts Git et un faux `docker`.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use hmac::{Hmac, KeyInit, Mac};
use roselet_hook::hooks::{self, Hook};
use roselet_hook::runs::{self, Run, State, Step, Trigger};
use roselet_hook::{Settings, deploy, keys, server};

/// Dossier effacé à la fin du test.
struct Folder(PathBuf);

impl Folder {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "roselet-hook-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn settings(&self) -> Settings {
        let docker = self.0.join("docker");
        let script = "#!/bin/sh\necho \"$PWD|$*|${SECRET_OF_THE_RECEIVER-unset}\" >> \"$(dirname \"$0\")/calls\"\necho deploying\n[ -e broken ] && { echo boom >&2; exit 1; }\nexit 0\n";
        std::fs::write(&docker, script).unwrap();
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
        Settings {
            docker,
            protocols: "file".into(),
            ..Settings::new(self.0.join("data"))
        }
    }

    fn calls(&self) -> Vec<String> {
        let text = std::fs::read_to_string(self.0.join("calls")).unwrap_or_default();
        text.lines().map(str::to_owned).collect()
    }

    fn git(&self, args: &[&str]) {
        let done = Command::new("git")
            .current_dir(self.repo())
            .args(["-c", "user.name=t", "-c", "user.email=t@example.org"])
            .args(["-c", "init.defaultBranch=main"])
            .args(args)
            .output()
            .unwrap();
        assert!(done.status.success(), "{args:?} {done:?}");
    }

    fn repo(&self) -> PathBuf {
        let repo = self.0.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        repo
    }

    fn commit(&self, file: &str, content: &str, message: &str) {
        let path = self.repo().join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", message]);
    }

    fn hook(&self, project: &str) -> Hook {
        Hook {
            project: project.into(),
            repo: format!("file://{}", self.repo().display()),
            branch: "main".into(),
            files: vec!["app/compose.yaml".into()],
            every: 0,
            build: true,
            pull: false,
            images: false,
            secret: format!("secret-of-{project}"),
        }
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn save(settings: &Settings, hooks: &[Hook]) {
    let bytes = serde_json::to_vec(hooks).unwrap();
    roselet_hook::write_private(&settings.dir.join("hooks.json"), &bytes).unwrap();
}

async fn deploy_now(settings: &Settings, hook: &Hook, by: Trigger) -> Option<Run> {
    deploy::deploy(settings, hook, by).await
}

#[tokio::test]
async fn a_branch_is_deployed_and_local_files_stay() {
    let folder = Folder::new();
    let settings = folder.settings();
    folder.git(&["init", "-q"]);
    folder.commit("app/compose.yaml", "services: {}\n", "premier\n\ndétail");
    folder.commit("app/old.txt", "x", "fichier de trop");
    let hook = folder.hook("web");
    let checkout = settings.checkout("web");
    // Posé avant le premier déploiement.
    std::fs::create_dir_all(checkout.join("app")).unwrap();
    std::fs::write(checkout.join("app/.env"), "A=1\n").unwrap();

    let run = deploy_now(&settings, &hook, Trigger::Check).await.unwrap();
    assert_eq!((run.state, run.step), (State::Done, Step::Compose));
    assert_eq!(run.subject, "fichier de trop");
    assert_eq!(run.output, "deploying\n");
    assert_eq!(run.commit.len(), 40);
    assert_eq!(
        folder.calls(),
        [format!(
            "{}|compose -p web -f app/compose.yaml up -d --remove-orphans --build|unset",
            checkout.display()
        )]
    );
    // Rien de neuf : ni une vérification ni un webhook ne redéploient ; le bouton, si.
    assert!(deploy_now(&settings, &hook, Trigger::Check).await.is_none());
    assert!(deploy_now(&settings, &hook, Trigger::Push).await.is_none());
    assert!(
        deploy_now(&settings, &hook, Trigger::Manual)
            .await
            .is_some()
    );

    // Fichier suivi changé ou retiré ; `.env` et données gardés.
    std::fs::write(checkout.join("app/compose.yaml"), "retouché").unwrap();
    std::fs::write(checkout.join("app/data.db"), "données").unwrap();
    folder.git(&["rm", "-q", "app/old.txt"]);
    folder.commit("app/compose.yaml", "services: {a: {}}\n", "suite");
    let run = deploy_now(&settings, &hook, Trigger::Push).await.unwrap();
    assert_eq!(run.subject, "suite");
    let read = |file: &str| std::fs::read_to_string(checkout.join(file));
    assert_eq!(read("app/compose.yaml").unwrap(), "services: {a: {}}\n");
    assert_eq!(read("app/.env").unwrap(), "A=1\n");
    assert_eq!(read("app/data.db").unwrap(), "données");
    assert!(read("app/old.txt").is_err());
    let runs = runs::load(&settings, "web");
    let by: Vec<Trigger> = runs.iter().map(|run| run.by).collect();
    assert_eq!(by, [Trigger::Push, Trigger::Manual, Trigger::Check]);
}

#[tokio::test]
async fn failures_are_kept_without_filling_the_history() {
    let folder = Folder::new();
    let settings = folder.settings();
    folder.git(&["init", "-q"]);
    folder.commit("broken", "", "cassé");
    let hook = folder.hook("web");
    let run = deploy_now(&settings, &hook, Trigger::Check).await.unwrap();
    assert_eq!((run.state, run.step), (State::Failed, Step::Compose));
    assert!(run.output.contains("boom"));
    // Même commit : la vérification n'insiste pas, un nouveau webhook réessaie.
    assert!(deploy_now(&settings, &hook, Trigger::Check).await.is_none());
    assert!(deploy_now(&settings, &hook, Trigger::Push).await.is_some());

    let gone = Hook {
        branch: "absente".into(),
        ..hook.clone()
    };
    for _ in 0..3 {
        let run = deploy_now(&settings, &gone, Trigger::Check).await.unwrap();
        assert_eq!((run.state, run.step), (State::Failed, Step::Git));
        assert!(!run.output.is_empty());
    }
    assert_eq!(runs::load(&settings, "web").len(), 3);
    // Un protocole non permis n'est jamais essayé.
    let strict = Settings {
        protocols: "https:http".into(),
        ..settings.clone()
    };
    let run = deploy_now(&strict, &hook, Trigger::Manual).await.unwrap();
    assert_eq!(run.step, Step::Git);
    assert!(run.output.contains("not allowed"), "{}", run.output);

    // Arrêt du récepteur en plein déploiement.
    runs::save(&settings, "web", &Run::new(Trigger::Push));
    runs::interrupt(&settings, "web");
    assert_eq!(runs::load(&settings, "web")[0].state, State::Interrupted);
}

fn post(address: SocketAddr, path: &str, headers: &str, body: &[u8]) -> String {
    let mut stream = TcpStream::connect(address).unwrap();
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).unwrap();
    let _ = stream.write_all(body);
    let mut answer = String::new();
    let _ = stream.read_to_string(&mut answer);
    answer.lines().next().unwrap_or_default().to_owned()
}

fn signed(event: &str, secret: &str, body: &[u8]) -> String {
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(body);
    let bytes = mac.finalize().into_bytes();
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("X-GitHub-Event: {event}\r\nX-Hub-Signature-256: sha256={hex}\r\n")
}

fn wait(what: &str, ready: impl Fn() -> bool) {
    let started = Instant::now();
    while !ready() {
        assert!(started.elapsed() < Duration::from_secs(30), "{what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Exécutable à la place d'un vrai programme.
fn program(path: &Path, script: &str) {
    std::fs::write(path, script).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[tokio::test]
async fn a_private_repository_is_read_with_the_key_of_its_stack() {
    let folder = Folder::new();
    // Comme un serveur SSH : lance ici la commande demandée par Git, et note ses options.
    let ssh = folder.0.join("ssh");
    program(
        &ssh,
        "#!/bin/sh\necho \"$*\" >> \"$(dirname \"$0\")/ssh-calls\"\nfor last; do :; done\nexec sh -c \"$last\"\n",
    );
    // Certaines versions laissent la clé lisible par tous.
    let ssh_keygen = folder.0.join("ssh-keygen");
    program(
        &ssh_keygen,
        "#!/bin/sh\nssh-keygen \"$@\" || exit 1\nfor last; do :; done\nchmod 644 \"$last\"\n",
    );
    let settings = Settings {
        ssh,
        ssh_keygen,
        protocols: "ssh".into(),
        ..folder.settings()
    };
    folder.git(&["init", "-q"]);
    folder.commit("app/compose.yaml", "services: {}\n", "privé");
    let wanted = hooks::Wanted {
        project: "web".into(),
        repo: format!("ssh://git@example.org{}", folder.repo().display()),
        branch: "main".into(),
        files: vec!["app/compose.yaml".into()],
        ..Default::default()
    };
    hooks::set(&settings, wanted.clone()).unwrap();
    let key = keys::public(&settings, "web").unwrap();
    assert!(key.starts_with("ssh-ed25519 "), "{key}");
    let private = settings.dir.join("keys/web");
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&private), 0o600);
    assert_eq!(mode(private.parent().unwrap()), 0o700);

    let hook = hooks::load(&settings).unwrap().remove(0);
    let run = deploy_now(&settings, &hook, Trigger::Push).await.unwrap();
    assert_eq!((run.state, run.subject.as_str()), (State::Done, "privé"));
    let calls = std::fs::read_to_string(folder.0.join("ssh-calls")).unwrap();
    assert!(
        calls.contains(&format!("-i {}", private.display())),
        "{calls}"
    );
    assert!(calls.contains("BatchMode=yes"), "{calls}");

    // Même clé quand les réglages changent ; oubliée quand le dépôt redevient public.
    hooks::set(&settings, wanted.clone()).unwrap();
    assert_eq!(keys::public(&settings, "web").unwrap(), key);
    let public = hooks::Wanted {
        repo: "https://example.org/a/b".into(),
        ..wanted
    };
    hooks::set(&settings, public).unwrap();
    assert!(keys::public(&settings, "web").is_none() && !private.exists());
}

#[tokio::test]
async fn images_are_updated_without_a_repository() {
    let folder = Folder::new();
    let settings = Settings {
        image: "hook:test".into(),
        ..folder.settings()
    };
    std::fs::create_dir_all(&settings.dir).unwrap();
    let at = |name: &str| folder.0.join(name);
    // `next` : conteneurs après la mise à jour.
    program(
        &settings.docker,
        "#!/bin/sh\ncd \"$(dirname \"$0\")\"\n[ \"$1\" = ps ] && { cat ps; exit; }\necho \"$*\" >> calls\necho working\n[ -e broken ] && exit 1\ncase \"$*\" in *' up '*) [ ! -e next ] || mv next ps ;; esac\n",
    );
    let hook = Hook {
        repo: String::new(),
        branch: String::new(),
        files: vec!["/srv/a b/compose.yaml".into(), "/srv/more/x.yml".into()],
        images: true,
        ..folder.hook("web")
    };

    // Arrêtée exprès : seul un appel ou le bouton s'en plaint.
    std::fs::write(at("ps"), "").unwrap();
    assert!(deploy_now(&settings, &hook, Trigger::Check).await.is_none());
    let run = deploy_now(&settings, &hook, Trigger::Push).await.unwrap();
    assert_eq!((run.state, run.step), (State::Failed, Step::Pull));
    assert!(folder.calls().is_empty());

    // Un nom qui passerait pour une option est ignoré.
    std::fs::write(
        at("ps"),
        "aaaaaaaaaaaa web\nbbbbbbbbbbbb db\ncccccccccccc web\ndddddddddddd --all\n",
    )
    .unwrap();
    assert!(deploy_now(&settings, &hook, Trigger::Check).await.is_none());
    let helper = "run --rm --network none --security-opt label=disable \
        --mount type=bind,src=/var/run/docker.sock,dst=/var/run/docker.sock \
        --mount type=bind,src=/srv/a b,dst=/srv/a b,readonly \
        --mount type=bind,src=/srv/more,dst=/srv/more,readonly \
        --workdir /srv/a b --entrypoint docker hook:test \
        compose -p web -f /srv/a b/compose.yaml -f /srv/more/x.yml";
    assert_eq!(
        folder.calls(),
        [
            format!("{helper} pull --ignore-buildable db web"),
            format!("{helper} up -d --no-deps db web"),
        ]
    );
    // Rien n'a changé : pas de ligne en plus dans l'historique.
    assert_eq!(runs::load(&settings, "web").len(), 1);

    std::fs::write(at("next"), "eeeeeeeeeeee web\nbbbbbbbbbbbb db\n").unwrap();
    let run = deploy_now(&settings, &hook, Trigger::Check).await.unwrap();
    assert_eq!((run.state, run.step), (State::Done, Step::Compose));
    assert_eq!(run.output, "working\nworking\n");
    assert!(deploy_now(&settings, &hook, Trigger::Push).await.is_some());

    std::fs::write(at("broken"), "").unwrap();
    for _ in 0..3 {
        let run = deploy_now(&settings, &hook, Trigger::Check).await.unwrap();
        assert_eq!((run.state, run.step), (State::Failed, Step::Pull));
    }
    assert_eq!(runs::load(&settings, "web").len(), 4);
    let problem = deploy::find_files(&settings, &hook.files).unwrap_err();
    assert_eq!(problem.code(), "missing");
}

#[test]
fn one_address_serves_every_stack() {
    let folder = Folder::new();
    let settings = folder.settings();
    folder.git(&["init", "-q"]);
    folder.commit("app/compose.yaml", "services: {}\n", "premier");
    let other = Hook {
        repo: "file:///ailleurs".into(),
        ..folder.hook("other")
    };
    let staging = Hook {
        branch: "staging".into(),
        ..folder.hook("staging")
    };
    // `api` vient du même dépôt que `web` : un seul webhook suffit aux deux.
    let pictures = Hook {
        repo: String::new(),
        branch: String::new(),
        images: true,
        ..folder.hook("pictures")
    };
    let hooks = [
        other,
        folder.hook("web"),
        folder.hook("api"),
        staging,
        pictures,
    ];
    save(&settings, &hooks);

    let (send, receive) = std::sync::mpsc::channel();
    let used = settings.clone();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            send.send(listener.local_addr().unwrap()).unwrap();
            let forever = std::future::pending();
            server::serve(used, listener, forever).await.unwrap();
        });
    });
    let address = receive.recv().unwrap();

    let push = br#"{"ref":"refs/heads/main"}"#;
    let refused = "HTTP/1.1 403 Forbidden";
    assert_eq!(post(address, "/", "", push), refused);
    assert_eq!(
        post(address, "/", &signed("push", "faux", push), push),
        refused
    );
    let stolen = signed("push", "secret-of-web", push);
    let altered = br#"{"ref":"refs/heads/evil"}"#;
    assert_eq!(post(address, "/", &stolen, altered), refused);
    assert!(runs::seen(&settings, "web").is_none());

    // Essai envoyé par GitHub à la création, quel que soit le chemin gardé par le proxy.
    let ping = br#"{"zen":"Keep it logically awesome."}"#;
    let ok = "HTTP/1.1 200 OK";
    let headers = signed("ping", "secret-of-web", ping);
    assert_eq!(post(address, "/x/y?app=roselet", &headers, ping), ok);
    assert!(runs::seen(&settings, "web").is_some());
    let feature = br#"{"ref":"refs/heads/feature"}"#;
    let headers = signed("push", "secret-of-web", feature);
    assert_eq!(post(address, "/", &headers, feature), ok);
    std::thread::sleep(Duration::from_millis(1500));
    assert!(folder.calls().is_empty());

    let headers = signed("push", "secret-of-web", push);
    let accepted = "HTTP/1.1 202 Accepted";
    assert_eq!(post(address, "/", &headers, push), accepted);
    let done = |project: &str| {
        let runs = runs::load(&settings, project);
        runs.first().is_some_and(|run| run.state == State::Done)
    };
    wait("web and api", || done("web") && done("api"));
    assert_eq!(folder.calls().len(), 2);
    assert!(runs::load(&settings, "other").is_empty());
    assert!(runs::load(&settings, "staging").is_empty());

    // GitLab : le secret dans un en-tête, avec ses propres noms d'événements.
    let gitlab = |event: &str, secret: &str| {
        format!("X-Gitlab-Event: {event}\r\nX-Gitlab-Token: {secret}\r\n")
    };
    let headers = gitlab("Push Hook", "faux");
    assert_eq!(post(address, "/", &headers, push), refused);
    let headers = gitlab("Tag Push Hook", "secret-of-staging");
    assert_eq!(post(address, "/", &headers, push), ok);
    let pushed = br#"{"ref":"refs/heads/staging"}"#;
    let headers = gitlab("Push Hook", "secret-of-staging");
    assert_eq!(post(address, "/", &headers, pushed), accepted);
    wait("gitlab", || !runs::load(&settings, "staging").is_empty());

    // Appel simple : seulement pour une stack sans dépôt.
    let bearer = |secret: &str| format!("Authorization: Bearer {secret}\r\n");
    let bad = bearer("secret-of-web");
    assert_eq!(post(address, "/", &bad, push), refused);
    assert_eq!(post(address, "/?key=secret-of-web", "", push), refused);
    assert_eq!(post(address, "/?key=", "", b""), refused);
    assert!(runs::load(&settings, "pictures").is_empty());
    let url = "/x?app=roselet&key=secret-of-pictures";
    assert_eq!(post(address, url, "", b""), accepted);
    let headers = bearer("secret-of-pictures");
    assert_eq!(post(address, "/", &headers, b"{}"), accepted);
    wait("pictures", || !runs::load(&settings, "pictures").is_empty());

    // Trop gros : refusé sans bloquer la suite.
    let huge = vec![b'x'; 6 * 1024 * 1024];
    let answer = post(address, "/", &signed("push", "secret-of-web", &huge), &huge);
    assert!(answer.is_empty() || answer.contains("413"), "{answer}");
    let web = || {
        folder
            .calls()
            .iter()
            .filter(|c| c.contains("-p web"))
            .count()
    };
    assert_eq!(web(), 1);
    runs::ask(&settings, "web", Trigger::Manual).unwrap();
    wait("button", || web() == 2);
}

/// Commandes lancées par le plugin.
#[test]
fn the_commands_answer_in_json() {
    let folder = Folder::new();
    let dir = folder.0.join("cli");
    let run = |args: &[&str], input: &str| {
        let out = Command::new(env!("CARGO_BIN_EXE_roselet-hook"))
            .args(args)
            .env("ROSELET_HOOK_DIR", &dir)
            .env("ROSELET_HOOK_INPUT", input)
            .output()
            .unwrap();
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()
    };
    let wanted = |repo: &str| {
        format!(
            r#"{{"project":"web","repo":"{repo}","branch":"main","files":["app/compose.yaml"],"every":5,"env":"KEY=motdepasse\n"}}"#
        )
    };
    assert_eq!(run(&["set"], "pas du json motdepasse")["error"], "storage");
    assert_eq!(run(&["set"], &wanted("ext::sh -c id"))["error"], "repo");
    assert_eq!(run(&["deploy", "web"], "")["error"], "unknown");

    let answer = run(&["set"], &wanted("https://example.org/a/b"));
    assert!(answer["key"].is_null());
    let secret = answer["secret"].clone();
    assert_eq!(secret.as_str().unwrap().len(), 64);
    // Montré une seule fois, et gardé quand les réglages changent.
    assert!(run(&["set"], &wanted("https://example.org/a/c"))["secret"].is_null());
    let answer = run(&["set"], &wanted("git@example.org:a/c.git"));
    let key = answer["key"].clone();
    assert!(key.as_str().unwrap().starts_with("ssh-ed25519 "));
    assert!(answer["secret"].is_null());
    assert_eq!(run(&["list"], "")["stacks"][0]["key"], key);
    run(&["set"], &wanted("https://example.org/a/c"));
    let list = run(&["list"], "");
    assert_eq!(list["stacks"][0]["repo"], "https://example.org/a/c");
    assert!(list["stacks"][0]["last"].is_null());
    let shown = list.to_string();
    assert!(!shown.contains(secret.as_str().unwrap()) && !shown.contains("motdepasse"));

    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let env = dir.join("stacks/web/app/.env");
    assert_eq!(std::fs::read_to_string(&env).unwrap(), "KEY=motdepasse\n");
    assert_eq!((mode(&env), mode(&dir.join("hooks.json"))), (0o600, 0o600));

    run(&["deploy", "web"], "");
    assert_eq!(run(&["runs", "web"], "")["waiting"], true);
    assert_ne!(run(&["secret", "web"], "")["secret"], secret);
    run(&["remove", "web"], "");
    assert_eq!(run(&["runs", "web"], "")["error"], "unknown");
    assert!(env.exists());
    let settings = Settings::new(dir.clone());
    assert!(hooks::load(&settings).unwrap().is_empty());
    assert!(!runs::is_waiting(&settings, "web"));
}
