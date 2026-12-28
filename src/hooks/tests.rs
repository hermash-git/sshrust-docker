use super::*;
use crate::containers::tests::{calls, click, page, reply, timer, ui};
use sshrust_plugin_sdk::Plugin;
use sshrust_plugin_sdk::api::{Event, Response};

const LS: &str = r#"[{"Name":"site","Status":"running(1)","ConfigFiles":"/srv/site/compose.yml"}]"#;
const FOUND: &str =
    r#"[{"Id":"r1","State":"running","Image":"ghcr.io/hermash-git/roselet-hook:0.1.0"}]"#;
const SECRET: &str = "5ec7e75ec7e75ec7e7";

fn inspect(image: &str) -> String {
    json!({
        "State": {"Running": true},
        "Config": {"Image": image, "Env": ["PATH=/bin", "ROSELET_HOOK_DIR=/data/hook"]},
        "HostConfig": {
            "PortBindings": {"8480/tcp": [{"HostIp": "127.0.0.1", "HostPort": "9000"}]},
            "NetworkMode": "proxy",
        },
    })
    .to_string()
}

/// Onglet Stacks, une stack « site » en place.
fn tab() -> DockerPlugin {
    let mut plugin = DockerPlugin::default();
    plugin.handle(Event::Init {
        api: "0.5".into(),
        lang: "fr".into(),
        granted: vec![
            Permission::Docker,
            Permission::DockerFiles,
            Permission::Storage,
        ],
        docker_hosts: vec![4, 5],
    });
    select(&mut plugin, "host", "#4");
    let response = select(&mut plugin, "tab", "tab-compose");
    let id = response.requests.iter().find_map(|r| match r {
        Request::DockerCompose { id, .. } => Some(id.clone()),
        _ => None,
    });
    plugin.handle(Event::DockerOutput {
        id: id.expect("compose ls"),
        status: Some(0),
        stdout: LS.into(),
        stderr: String::new(),
        truncated: false,
    });
    plugin
}

fn select(plugin: &mut DockerPlugin, id: &str, value: &str) -> Response {
    let (id, value) = (id.into(), value.into());
    ui(plugin, UiEvent::Select { id, value })
}

fn input(plugin: &mut DockerPlugin, id: &str, value: &str) {
    let (id, value) = (id.into(), value.into());
    ui(plugin, UiEvent::Input { id, value });
}

/// Répond à la demande dont le chemin contient `path`.
fn answer_to(
    plugin: &mut DockerPlugin,
    from: &Response,
    path: &str,
    status: u16,
    body: &str,
) -> Response {
    let all = calls(from);
    let call = all.iter().find(|c| c.1.contains(path));
    let call = call.unwrap_or_else(|| panic!("{path} absent de {all:?}"));
    reply(plugin, &call.0, status, body)
}

fn body(response: &Response, path: &str) -> Value {
    let found = response.requests.iter().find_map(|r| match r {
        Request::Docker {
            path: p,
            body: Some(body),
            ..
        } if p.contains(path) => serde_json::from_str(body).ok(),
        _ => None,
    });
    found.expect("corps")
}

/// Exécute la commande demandée au récepteur, qui répond `said`.
fn run(plugin: &mut DockerPlugin, from: &Response, said: &str) -> Response {
    let started = answer_to(plugin, from, "/exec", 201, r#"{"Id":"e1"}"#);
    answer_to(
        plugin,
        &started,
        "POST /exec/e1/start",
        200,
        &format!("{said}\r\n"),
    )
}

fn stack(state: &str) -> String {
    json!({"version": "0.1.0", "dir": "/data/hook", "stacks": [{
        "project": "blog", "repo": "https://github.com/moi/blog.git", "branch": "main",
        "files": [], "every": 0, "build": true, "pull": false, "waiting": false, "seen": 100,
        "last": {"at": 100, "seconds": 4, "by": "push", "state": state, "step": "compose",
            "commit": "0123456789abcdef", "subject": "corrige", "output": ""},
    }]})
    .to_string()
}

/// Récepteur trouvé en marche ; la réponse est celle après la lecture des stacks.
fn found(plugin: &mut DockerPlugin, from: &Response, image: &str, list: &str) -> Response {
    let look = answer_to(plugin, from, "roselet.hook", 200, FOUND);
    let list_asked = answer_to(plugin, &look, "/containers/r1/json", 200, &inspect(image));
    assert_eq!(
        body(&list_asked, "/exec")["Cmd"],
        json!(["roselet-hook", "list"])
    );
    run(plugin, &list_asked, list)
}

fn ready(state: &str) -> (DockerPlugin, Response) {
    let mut plugin = tab();
    let open = click(&mut plugin, "hooks-open");
    let shown = found(&mut plugin, &open, IMAGE, &stack(state));
    (plugin, shown)
}

#[test]
fn the_image_is_the_version_of_the_receiver() {
    let version = include_str!("../../hook/Cargo.toml")
        .lines()
        .find_map(|l| l.strip_prefix("version = \""))
        .map(|v| v.trim_end_matches('"'));
    assert_eq!(IMAGE.rsplit_once(':').map(|(_, v)| v), version);
}

#[test]
fn the_receiver_is_downloaded_created_and_started() {
    let mut plugin = tab();
    let open = click(&mut plugin, "hooks-open");
    let shown = answer_to(&mut plugin, &open, "roselet.hook", 200, "[]");
    assert!(page(&shown).contains("Installer le récepteur"));

    input(&mut plugin, "hook:dir", "/srv/../etc");
    let refused = click(&mut plugin, "hook-install");
    assert!(calls(&refused).is_empty() && page(&refused).contains("chemin complet"));

    input(&mut plugin, "hook:dir", "/volume1/hook");
    let image = click(&mut plugin, "hook-install");
    let pull = answer_to(&mut plugin, &image, "GET /images/", 404, "{}");
    let Some(Request::DockerStream { id, path, post, .. }) = pull.requests.first() else {
        panic!("téléchargement attendu");
    };
    assert!(*post && path.ends_with(IMAGE));
    // Changer d'hôte maintenant laisserait le travail à moitié fait.
    let stay = select(&mut plugin, "host", "#5");
    assert!(stay.requests.is_empty() && plugin.host == Some(4));

    let create = plugin.handle(Event::DockerEnd {
        id: id.clone(),
        error: None,
    });
    let config = body(&create, "/containers/create?name=roselet-hook");
    let host = &config["HostConfig"];
    assert_eq!(config["Image"], IMAGE);
    assert_eq!(config["Env"][0], "ROSELET_HOOK_DIR=/volume1/hook");
    // Même chemin dedans et dehors, et joignable seulement du serveur par défaut.
    assert_eq!(host["Binds"][0], "/volume1/hook:/volume1/hook");
    assert_eq!(host["PortBindings"]["8480/tcp"][0]["HostIp"], "127.0.0.1");
    let start = answer_to(&mut plugin, &create, "create", 201, r#"{"Id":"r1"}"#);
    let look = answer_to(&mut plugin, &start, "POST /containers/r1/start", 204, "");
    let shown = found(&mut plugin, &look, IMAGE, r#"{"stacks":[]}"#);
    assert!(page(&shown).contains("Aucune stack reliée"));
    assert_eq!(timer(&shown), Some(SLOW));
}

#[test]
fn an_update_keeps_the_settings_of_the_old_receiver() {
    let mut plugin = tab();
    let open = click(&mut plugin, "hooks-open");
    let shown = found(&mut plugin, &open, "x/roselet-hook:0.0.9", &stack("done"));
    assert!(page(&shown).contains("Mettre à jour"));
    let image = click(&mut plugin, "hook-install");
    let stop = answer_to(&mut plugin, &image, "GET /images/", 200, "{}");
    let remove = answer_to(&mut plugin, &stop, "POST /containers/r1/stop", 204, "");
    let create = answer_to(&mut plugin, &remove, "DELETE /containers/r1", 204, "");
    let config = body(&create, "create");
    let host = &config["HostConfig"];
    assert_eq!(config["Env"][0], "ROSELET_HOOK_DIR=/data/hook");
    assert_eq!(host["PortBindings"]["8480/tcp"][0]["HostPort"], "9000");
    assert_eq!(host["NetworkMode"], "proxy");
    // Port déjà pris : l'erreur est dite, et la page relit ce qui reste.
    let failed = answer_to(
        &mut plugin,
        &create,
        "create",
        409,
        r#"{"message":"conflict"}"#,
    );
    assert!(page(&failed).contains("conflict"));
    assert!(calls(&failed)[0].1.contains("roselet.hook"));
}

#[test]
fn linking_a_running_stack_warns_copies_its_env_and_shows_the_secret_once() {
    let (mut plugin, _) = ready("done");
    click(&mut plugin, "hook-link");
    let chosen = select(&mut plugin, "hook:stack", "site");
    let mounts = json!([{
        "Labels": {"com.docker.compose.project.working_dir": "/srv/site"},
        "Mounts": [
            {"Type": "bind", "Source": "/srv/site/data"},
            {"Type": "bind", "Source": "/mnt/films"},
            {"Type": "bind", "Source": "/var/run/docker.sock"},
            {"Type": "volume", "Source": "/var/lib/docker/volumes/x"},
        ],
    }]);
    let warned = answer_to(
        &mut plugin,
        &chosen,
        "compose.project%3Dsite",
        200,
        &mounts.to_string(),
    );
    let shown = page(&warned);
    assert!(shown.contains("/srv/site/data  ←") && shown.contains("/data/hook/stacks/site"));
    assert!(shown.contains("/mnt/films") && !shown.contains("docker.sock"));
    assert!(!shown.contains("volumes/x"));
    let enabled = |r: &Response| {
        let page = page(r);
        let button = page.split("\"id\":\"hook-link-save\"").nth(1).unwrap();
        button
            .split('}')
            .next()
            .unwrap()
            .contains("\"enabled\":true")
    };
    assert!(!enabled(&warned), "l'avertissement doit être lu");
    let read = ui(
        &mut plugin,
        UiEvent::Toggle {
            id: "hook:understood".into(),
            value: true,
        },
    );
    assert!(enabled(&read));

    input(&mut plugin, "hook:repo", "github.com/moi/site");
    let refused = click(&mut plugin, "hook-link-save");
    assert!(refused.requests.is_empty() && page(&refused).contains("adresse sans mot de passe"));
    input(&mut plugin, "hook:repo", "https://github.com/moi/site");
    let env = click(&mut plugin, "hook-link-save");
    let Some(Request::StackRead { id, file, .. }) = env.requests.first() else {
        panic!("lecture du .env attendue");
    };
    assert_eq!(file, "/srv/site/.env");
    let set = plugin.handle(Event::StackFile {
        id: id.clone(),
        file: file.clone(),
        content: Some("PASS=a \"b\"\n".into()),
        version: Some("v".into()),
        place: None,
    });
    let config = body(&set, "/containers/r1/exec");
    assert_eq!(config["Cmd"], json!(["roselet-hook", "set"]));
    let sent = config["Env"][0].as_str().unwrap();
    let sent = sent.strip_prefix("ROSELET_HOOK_INPUT=").unwrap();
    let sent: Value = serde_json::from_str(sent).unwrap();
    assert_eq!(sent["project"], "site");
    assert_eq!(sent["env"], "PASS=a \"b\"\n");

    let done = run(&mut plugin, &set, &json!({ "secret": SECRET }).to_string());
    let shown = page(&done);
    assert!(shown.contains(SECRET));
    assert!(shown.contains("https://github.com/moi/site/settings/hooks/new"));
    assert!(!format!("{:?}", done.requests).contains(SECRET));
    let back = click(&mut plugin, "hook-back");
    assert!(!page(&back).contains(SECRET));
    assert!(plugin.hooks.reveal.is_none(), "oublié");
}

fn toggle(plugin: &mut DockerPlugin, id: &str, value: bool) -> Response {
    let id = id.into();
    ui(plugin, UiEvent::Toggle { id, value })
}

fn sent(response: &Response) -> Value {
    let config = body(response, "/containers/r1/exec");
    let text = config["Env"][0].as_str().unwrap();
    serde_json::from_str(text.strip_prefix("ROSELET_HOOK_INPUT=").unwrap()).unwrap()
}

#[test]
fn a_private_repository_gives_its_key_then_its_webhook() {
    const KEY: &str = "ssh-ed25519 AAAAC3 roselet-hook perso";
    let (mut plugin, _) = ready("done");
    click(&mut plugin, "hook-link");
    input(&mut plugin, "hook:name", "perso");
    toggle(&mut plugin, "hook:private", true);
    // Adresse copiée du navigateur après avoir coché la case.
    input(&mut plugin, "hook:repo", "https://gitlab.com/moi/perso");
    let set = click(&mut plugin, "hook-link-save");
    assert_eq!(sent(&set)["repo"], "git@gitlab.com:moi/perso.git");
    let said = json!({ "secret": SECRET, "key": KEY }).to_string();
    let shown = page(&run(&mut plugin, &set, &said));
    assert!(shown.contains(KEY) && shown.contains(SECRET));
    assert!(shown.contains("https://gitlab.com/moi/perso/-/settings/repository"));
    assert!(shown.contains("https://gitlab.com/moi/perso/-/hooks"));
    assert!(shown.contains("Secret token") && !shown.contains("Payload URL"));

    // La clé se retrouve dans les réglages ; décocher rend l'adresse publique.
    let back = click(&mut plugin, "hook-back");
    let mut list: Value = serde_json::from_str(&stack("done")).unwrap();
    list["stacks"][0]["repo"] = json!("git@github.com:moi/blog.git");
    list["stacks"][0]["key"] = json!(KEY);
    let shown = found(&mut plugin, &back, IMAGE, &list.to_string());
    assert!(page(&shown).contains("dépôt privé") && !page(&shown).contains(KEY));
    let edit = page(&click(&mut plugin, "hook-edit:blog"));
    assert!(edit.contains(KEY) && edit.contains("github.com/moi/blog/settings/keys/new"));
    let public = page(&toggle(&mut plugin, "hook:private", false));
    assert!(public.contains("https://github.com/moi/blog\""), "{public}");
    toggle(&mut plugin, "hook:private", true);
    let set = click(&mut plugin, "hook-link-save");
    // Même clé, pas de nouveau secret : rien à copier.
    let said = json!({ "secret": null, "key": KEY }).to_string();
    let shown = run(&mut plugin, &set, &said);
    assert!(plugin.hooks.reveal.is_none() && page(&shown).contains("Réglages enregistrés"));
}

#[test]
fn a_stack_without_git_only_gets_its_images_updated() {
    let (mut plugin, _) = ready("done");
    // Pour une stack en place seulement.
    assert!(!page(&click(&mut plugin, "hook-link")).contains("hook:source"));
    select(&mut plugin, "hook:stack", "site");
    let images = plugin.source_label(true);
    let shown = page(&select(&mut plugin, "hook:source", images));
    assert!(shown.contains("/srv/site/compose.yml"));
    for hidden in [
        "hook:repo",
        "hook:branch",
        "hook:env",
        "hook:build",
        "5 min",
    ] {
        assert!(!shown.contains(hidden), "{hidden}");
    }
    input(
        &mut plugin,
        "hook:address",
        "https://exemple.fr/?app=roselet",
    );
    let set = click(&mut plugin, "hook-link-save");
    let settings = sent(&set);
    assert_eq!(settings["images"], true);
    assert_eq!(settings["files"], json!(["/srv/site/compose.yml"]));
    assert!(settings.get("env").is_none());

    // Fichiers gardés dans le conteneur d'un autre outil.
    let refused = run(
        &mut plugin,
        &set,
        r#"{"error":"missing","detail":"/x.yml"}"#,
    );
    assert!(page(&refused).contains("reliez la stack à un dépôt Git"));
    assert!(plugin.hooks.link.is_some(), "le formulaire reste");
    let set = click(&mut plugin, "hook-link-save");
    let said = json!({ "secret": SECRET, "key": null }).to_string();
    let shown = page(&run(&mut plugin, &set, &said));
    assert!(shown.contains(&format!("https://exemple.fr/?app=roselet&key={SECRET}")));
    assert!(shown.contains("Authorization: Bearer") && !shown.contains("Payload URL"));
}

#[test]
fn an_old_receiver_is_updated_before_linking() {
    let mut plugin = tab();
    let open = click(&mut plugin, "hooks-open");
    found(&mut plugin, &open, "x/roselet-hook:0.1.0", &stack("done"));
    for id in ["hook-link", "hook-edit:blog"] {
        let shown = click(&mut plugin, id);
        assert!(plugin.hooks.link.is_none(), "{id}");
        assert!(page(&shown).contains("récepteur à jour"), "{id}");
    }
}

#[test]
fn a_cut_answer_never_shows_the_secret() {
    let (mut plugin, _) = ready("done");
    click(&mut plugin, "hook-renew:blog");
    let renew = click(&mut plugin, "hook-yes");
    let cut = run(&mut plugin, &renew, &format!("{{\"secret\":\"{SECRET}"));
    assert!(!page(&cut).contains(SECRET) && plugin.error.is_some());
}

#[test]
fn deployments_are_followed_and_their_output_read() {
    let (mut plugin, shown) = ready("running");
    assert_eq!(timer(&shown), Some(FAST));
    let tick = plugin.handle(Event::Timer { id: TIMER.into() });
    let shown = found(&mut plugin, &tick, IMAGE, &stack("failed"));
    assert!(page(&shown).contains("Échec du déploiement"));
    assert_eq!(timer(&shown), Some(SLOW));

    let runs = ui(
        &mut plugin,
        UiEvent::Row {
            id: "hook-stacks".into(),
            row: "blog".into(),
        },
    );
    let said = json!({"waiting": false, "runs": [{"at": 100, "seconds": 4, "by": "push",
        "state": "failed", "step": "compose", "commit": "0123456789abcdef",
        "subject": "corrige", "output": "port is already allocated"}]});
    let shown = run(&mut plugin, &runs, &said.to_string());
    assert!(page(&shown).contains("port is already allocated"));

    let deploy = click(&mut plugin, "hook-deploy:blog");
    assert_eq!(
        body(&deploy, "/exec")["Cmd"],
        json!(["roselet-hook", "deploy", "blog"])
    );
    // Une stack inconnue ne lance rien.
    assert!(calls(&click(&mut plugin, "hook-deploy:autre")).is_empty());
}

#[test]
fn removing_asks_first_and_an_error_is_told() {
    let (mut plugin, _) = ready("done");
    let ask = click(&mut plugin, "hook-unlink:blog");
    assert!(ask.requests.is_empty() && page(&ask).contains("Délier blog"));
    click(&mut plugin, "hook-no");
    assert!(calls(&click(&mut plugin, "hook-yes")).is_empty());

    click(&mut plugin, "hook-unlink:blog");
    let unlink = click(&mut plugin, "hook-yes");
    let failed = run(&mut plugin, &unlink, r#"{"error":"unknown","detail":"x"}"#);
    assert!(page(&failed).contains("n'est plus reliée"));

    click(&mut plugin, "hook-uninstall");
    let stop = click(&mut plugin, "hook-yes");
    let remove = answer_to(&mut plugin, &stop, "/containers/r1/stop", 304, "");
    let look = answer_to(&mut plugin, &remove, "DELETE /containers/r1", 204, "");
    let gone = answer_to(&mut plugin, &look, "roselet.hook", 200, "[]");
    assert!(page(&gone).contains("Installer le récepteur"));
}

#[test]
fn back_returns_to_the_stack_it_was_opened_from() {
    let mut plugin = tab();
    let row = |id: &str, row: &str| UiEvent::Row {
        id: id.into(),
        row: row.into(),
    };
    ui(&mut plugin, row("stacks", "site"));
    let open = click(&mut plugin, "hooks-link");
    let shown = found(&mut plugin, &open, IMAGE, &stack("done"));
    // Pas encore reliée : le formulaire est prêt pour elle.
    assert!(page(&shown).contains("hook-link-save"));
    assert_eq!(
        plugin.hooks.link.as_ref().unwrap().stack.as_deref(),
        Some("site")
    );
    click(&mut plugin, "hook-back");
    click(&mut plugin, "hook-close");
    assert!(!plugin.hooks.is_open());
    assert_eq!(plugin.stacks.open_name(), Some("site"));
}

#[test]
fn the_public_address_is_remembered_per_host() {
    let (mut plugin, _) = ready("done");
    input(&mut plugin, "hook:address", "http://exemple.fr/?x");
    let saved = click(&mut plugin, "hook-address-save");
    assert!(saved.requests.contains(&Request::StorageSet {
        key: "hook-url:4".into(),
        value: Some("http://exemple.fr/?x".into()),
    }));
    assert!(page(&saved).contains("Sans https://"));
}
