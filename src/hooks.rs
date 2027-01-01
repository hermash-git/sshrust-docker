//! « Git et webhooks » : installer le récepteur (`hook/` de ce dépôt) sur le serveur, lui relier
//! des stacks (à un dépôt Git, ou pour leurs images seulement) et suivre ses déploiements. Le récepteur est un conteneur reconnu à son étiquette ;
//! ses réglages sont dans son dossier du serveur, donc le remplacer ne perd rien.
//!
//! On lui parle par `docker exec` : ses commandes répondent en JSON. Le secret d'un webhook
//! n'est donné qu'à sa création ; il reste en mémoire le temps d'être copié, jamais ailleurs.

mod address;
#[cfg(test)]
mod tests;
mod view;

use roselet_plugin_sdk::api::{
    ButtonStyle, GridColumn, GridRow, Icon, Language, Permission, Request, TextStyle, Tone,
    UiEvent, View,
};
use roselet_plugin_sdk::view::{card, muted, row, text};
use serde_json::{Value, json};

use crate::form::Field;
use crate::pull::Pull;
use crate::{
    DockerPlugin, Tab, action, caption, daemon_message, is_container_ref, is_project_name,
    is_safe_name, status,
};

pub(crate) const TIMER: &str = "hooks";
/// Version précise : la même image pour tous, jamais remplacée sans que l'utilisateur le demande.
const IMAGE: &str = "ghcr.io/hermash-git/roselet-hook:0.2.0";
const LABEL: &str = "roselet.hook";
const NAME: &str = "roselet-hook";
const FOLDER: &str = "/opt/roselet-hook";
const PORT: &str = "8480";
/// Secondes entre deux lectures : pendant un déploiement, puis au repos.
const FAST: u32 = 3;
const SLOW: u32 = 30;
/// Une variable d'environnement (nos réglages, `.env` compris) fait 128 Kio au plus sous Linux.
const MAX_INPUT: usize = 120 * 1024;
/// Vérifications proposées, en minutes.
const EVERY: [u32; 6] = [0, 5, 15, 60, 360, 1440];
/// Un registre public limite le nombre de téléchargements : pas plus souvent pour des images.
const IMAGES_EVERY: u32 = 60;
/// Dossiers montés montrés au plus.
const MAX_BINDS: usize = 12;

/// Qui peut joindre le récepteur.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Reach {
    /// `127.0.0.1` : un proxy ou un tunnel installé sur le serveur.
    #[default]
    Server,
    /// Toutes les adresses du serveur.
    Everyone,
    /// Aucun port : un proxy du même réseau Docker, ou les vérifications régulières.
    Closed,
}

impl Reach {
    const ALL: [Self; 3] = [Self::Server, Self::Everyone, Self::Closed];
}

/// Réglages du conteneur.
#[derive(Debug, Clone)]
struct Setup {
    dir: Field,
    port: Field,
    reach: Reach,
    /// Réseau Docker à rejoindre, vide = celui par défaut.
    network: String,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            dir: Field::new(FOLDER),
            port: Field::new(PORT),
            reach: Reach::default(),
            network: String::new(),
        }
    }
}

/// Récepteur trouvé sur le serveur.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Receiver {
    id: String,
    image: String,
    running: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Run {
    at: i64,
    seconds: u64,
    by: String,
    state: String,
    step: String,
    commit: String,
    subject: String,
    output: String,
}

impl Run {
    fn read(json: &Value) -> Option<Self> {
        let word = |key: &str| json[key].as_str().unwrap_or_default().to_owned();
        Some(Self {
            at: json["at"].as_i64()?,
            seconds: json["seconds"].as_u64().unwrap_or(0),
            by: word("by"),
            state: word("state"),
            step: word("step"),
            commit: word("commit"),
            subject: word("subject").chars().take(120).collect(),
            output: word("output"),
        })
    }
}

/// Stack reliée au récepteur.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Linked {
    project: String,
    repo: String,
    branch: String,
    files: Vec<String>,
    every: u32,
    build: bool,
    pull: bool,
    /// Sans dépôt : seules ses images sont mises à jour.
    images: bool,
    /// Clé publique à ajouter au dépôt privé.
    key: Option<String>,
    /// Un déploiement est demandé, pas encore commencé.
    waiting: bool,
    /// Dernier webhook accepté.
    seen: i64,
    last: Option<Run>,
}

impl Linked {
    fn read(json: &Value) -> Option<Self> {
        let project = json["project"].as_str().filter(|p| is_project_name(p))?;
        let word = |key: &str| json[key].as_str().unwrap_or_default().to_owned();
        Some(Self {
            project: project.to_owned(),
            repo: word("repo"),
            branch: word("branch"),
            files: json["files"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|f| f.as_str().map(str::to_owned))
                .collect(),
            every: json["every"].as_u64().unwrap_or(0).try_into().unwrap_or(0),
            build: json["build"] == true,
            pull: json["pull"] == true,
            images: json["images"] == true,
            key: json["key"].as_str().map(str::to_owned),
            waiting: json["waiting"] == true,
            seen: json["seen"].as_i64().unwrap_or(0),
            last: Run::read(&json["last"]),
        })
    }

    fn active(&self) -> bool {
        self.waiting || self.last.as_ref().is_some_and(|r| r.state == "running")
    }
}

/// Commande du récepteur.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Command {
    List,
    Runs(String),
    Deploy(String),
    Renew(String),
    Unlink(String),
    /// Stack et réglages (JSON).
    Set(String, String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    Look,
    Inspect,
    /// Lecture du `.env` actuel de la stack, avant de la relier.
    Env,
    Exec(Command),
    Run(Command),
    Image,
    Pull,
    Stop,
    Remove,
    Create,
    Start,
}

/// Ce que la suite d'étapes doit accomplir.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Goal {
    #[default]
    Look,
    Install,
    Uninstall,
    Command,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum EnvChoice {
    #[default]
    Keep,
    /// Celui de la stack en place.
    Copy,
    Write,
}

/// Formulaire « Relier une stack ».
#[derive(Debug)]
struct Link {
    /// Déjà reliée : son nom ne change plus.
    edit: bool,
    /// Stack en place choisie ; `None` = nouvelle.
    stack: Option<String>,
    name: Field,
    /// Mettre à jour les images d'une stack en place, sans dépôt.
    images: bool,
    /// Fichiers compose sur le serveur, avec `images`.
    paths: Vec<String>,
    /// Dépôt lu avec une clé SSH.
    private: bool,
    repo: Field,
    branch: Field,
    files: Field,
    every: u32,
    build: bool,
    pull: bool,
    env: EnvChoice,
    env_text: String,
    /// Identifiant unique de l'éditeur du `.env`.
    editor: u64,
    /// Dossiers du serveur que la stack en place utilise ; vrai = à côté de son fichier compose.
    binds: Option<Vec<(String, bool)>>,
    understood: bool,
}

/// Ce qu'il faut copier dans le dépôt. Le secret n'est montré qu'une fois.
#[derive(Debug)]
struct Reveal {
    project: String,
    /// Vide = stack sans dépôt.
    repo: String,
    secret: Option<String>,
    /// Clé publique, si elle vient d'être créée.
    key: Option<String>,
}

#[derive(Debug)]
struct Past {
    project: String,
    runs: Option<Vec<Run>>,
    /// Déploiement ouvert, par son heure.
    open: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Ask {
    Uninstall,
    Unlink(String),
    Renew(String),
}

#[derive(Debug, Default)]
pub(crate) struct Hooks {
    open: bool,
    goal: Goal,
    step: Option<Step>,
    /// Demande dont la réponse est attendue.
    waiting: String,
    pull: Option<Pull>,
    /// `None` = pas encore regardé ; `Some(None)` = pas installé.
    receiver: Option<Option<Receiver>>,
    stacks: Option<Vec<Linked>>,
    setup: Setup,
    /// Réglages d'un récepteur déjà installé ouverts.
    setting: bool,
    networks: Vec<String>,
    /// Adresse vue d'Internet, retenue par hôte.
    address: Field,
    address_asked: bool,
    /// Stack à relier dès que la liste est lue.
    wanted: Option<String>,
    link: Option<Link>,
    reveal: Option<Reveal>,
    past: Option<Past>,
    ask: Option<Ask>,
}

impl Hooks {
    pub(crate) fn is_open(&self) -> bool {
        self.open
    }

    /// Formulaire, réglages ou question à l'écran, ou secret montré une seule fois.
    pub(crate) fn is_typing(&self) -> bool {
        self.link.is_some() || self.setting || self.reveal.is_some() || self.ask.is_some()
    }

    /// Historique d'une stack affiché à la place de la liste.
    pub(crate) fn shows_past(&self) -> bool {
        self.past.is_some()
    }

    pub(crate) fn close(&mut self) {
        self.open = false;
        self.park();
    }

    /// Les champs peuvent quitter l'écran : ils reviendront avec leur texte.
    pub(crate) fn park(&mut self) {
        self.setup.dir.park();
        self.setup.port.park();
        self.address.park();
        if let Some(link) = &mut self.link {
            for field in [
                &mut link.name,
                &mut link.repo,
                &mut link.branch,
                &mut link.files,
            ] {
                field.park();
            }
        }
    }

    /// Une action de l'utilisateur est en cours : une autre se mêlerait à elle.
    fn busy(&self) -> bool {
        self.step.is_some() && self.goal != Goal::Look
    }

    /// Le conteneur est en cours de remplacement ou de suppression.
    fn installing(&self) -> bool {
        self.step.is_some() && matches!(self.goal, Goal::Install | Goal::Uninstall)
    }

    fn found(&self) -> Option<&Receiver> {
        self.receiver.as_ref()?.as_ref()
    }

    fn linked(&self, project: &str) -> Option<&Linked> {
        self.stacks.iter().flatten().find(|s| s.project == project)
    }
}

/// Dossier absolu du serveur, sans rien qui changerait le sens d'un montage (`source:cible`).
fn is_folder(path: &str) -> bool {
    path.len() <= 200
        && path.len() > 1
        && path.starts_with('/')
        && !path.ends_with('/')
        && !path.contains("//")
        && !path.contains([':', '\\', '"'])
        && !path.chars().any(char::is_control)
        && !path.split('/').any(|part| part == ".." || part == ".")
}

/// Le conteneur du récepteur. Le dossier garde le même chemin dedans et dehors : `./config` d'un
/// fichier compose doit désigner un vrai dossier du serveur.
fn container(setup: &Setup) -> Value {
    let dir = setup.dir.get();
    let ip = match setup.reach {
        Reach::Server => Some("127.0.0.1"),
        Reach::Everyone => Some(""),
        Reach::Closed => None,
    };
    let ports = match ip {
        Some(ip) => json!({"8480/tcp": [{"HostIp": ip, "HostPort": setup.port.get()}]}),
        None => json!({}),
    };
    let network = if setup.network.is_empty() {
        "bridge"
    } else {
        &setup.network
    };
    json!({
        "Image": IMAGE,
        "Env": [format!("ROSELET_HOOK_DIR={dir}")],
        "Labels": { LABEL: "1" },
        "ExposedPorts": {"8480/tcp": {}},
        "HostConfig": {
            "Binds": [format!("{dir}:{dir}"), "/var/run/docker.sock:/var/run/docker.sock"],
            "PortBindings": ports,
            "NetworkMode": network,
            "RestartPolicy": {"Name": "unless-stopped"},
            // SELinux interdirait le socket Docker à un conteneur.
            "SecurityOpt": ["label=disable"],
        },
    })
}

/// Réglages d'un récepteur en place (`/containers/{id}/json`).
fn setup_of(json: &Value) -> Setup {
    let dir = json["Config"]["Env"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .find_map(|v| v.strip_prefix("ROSELET_HOOK_DIR="))
        .filter(|dir| is_folder(dir));
    let host = &json["HostConfig"];
    let binding = &host["PortBindings"]["8480/tcp"][0];
    let port = binding["HostPort"].as_str().filter(|p| !p.is_empty());
    let network = host["NetworkMode"].as_str().unwrap_or_default();
    Setup {
        dir: Field::new(dir.unwrap_or(FOLDER)),
        port: Field::new(port.unwrap_or(PORT)),
        reach: match (port, binding["HostIp"].as_str()) {
            (None, _) => Reach::Closed,
            (_, Some("127.0.0.1")) => Reach::Server,
            _ => Reach::Everyone,
        },
        network: if matches!(network, "" | "default" | "bridge") {
            String::new()
        } else {
            network.to_owned()
        },
    }
}

/// Dossiers du serveur montés par les conteneurs d'une stack ; vrai = sous le dossier de son
/// fichier compose, donc sans doute écrits en relatif. Rien si elle est déjà dans `checkout`.
fn binds_of(json: &Value, checkout: &str) -> Vec<(String, bool)> {
    let mut out: Vec<(String, bool)> = Vec::new();
    for container in json.as_array().into_iter().flatten() {
        let folder = container["Labels"]["com.docker.compose.project.working_dir"]
            .as_str()
            .unwrap_or_default()
            .trim_end_matches('/');
        let inside = |path: &str, folder: &str| {
            path.strip_prefix(folder)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        };
        if inside(folder, checkout) {
            continue;
        }
        for mount in container["Mounts"].as_array().into_iter().flatten() {
            let Some(source) = mount["Source"].as_str() else {
                continue;
            };
            let system = [
                "/var/run",
                "/run",
                "/proc",
                "/sys",
                "/dev",
                "/etc/localtime",
            ]
            .iter()
            .any(|s| inside(source, s));
            if mount["Type"] != "bind" || system || out.iter().any(|(s, _)| s == source) {
                continue;
            }
            let near = !folder.is_empty() && inside(source, folder);
            out.push((source.chars().take(200).collect(), near));
        }
    }
    out.sort_by_key(|(source, near)| (!near, source.clone()));
    out
}

/// Réponse JSON d'une commande du récepteur ; `None` = autre chose (il n'a pas pu se lancer).
fn answer(body: &str) -> Option<Value> {
    body.lines()
        .map(str::trim)
        .filter(|line| line.starts_with('{'))
        .find_map(|line| serde_json::from_str(line).ok())
}

impl DockerPlugin {
    pub(crate) fn open_hooks(&mut self, wanted: Option<String>) -> Vec<Request> {
        self.hooks.open = true;
        self.hooks.wanted = wanted;
        self.error = None;
        self.notice = None;
        self.refresh_hooks()
    }

    /// Relit le récepteur et ses stacks, si la page est ouverte.
    pub(crate) fn refresh_hooks(&mut self) -> Vec<Request> {
        if !self.hooks.open {
            return Vec::new();
        }
        let mut requests = Vec::new();
        if let Some(host) = self.host.filter(|_| self.can(Permission::Storage))
            && !std::mem::replace(&mut self.hooks.address_asked, true)
        {
            requests.push(Request::StorageGet {
                key: format!("hook-url:{host}"),
            });
        }
        // L'heure du serveur, pour dater les déploiements.
        requests.extend(self.call("info", "GET", "/info".into()));
        requests.extend(self.call("hook-networks", "GET", "/networks".into()));
        requests.extend(self.look());
        requests
    }

    /// Adresse publique retenue ; `false` = une autre valeur.
    pub(crate) fn hook_address_read(&mut self, key: &str, value: Option<&str>) -> bool {
        if self.host.is_none_or(|h| key != format!("hook-url:{h}")) {
            return false;
        }
        // Tapée pendant la lecture : c'est elle qui compte.
        if self.hooks.address.get().is_empty() {
            self.hooks.address = Field::new(value.unwrap_or_default());
        }
        true
    }

    fn save_address(&mut self) -> Option<Request> {
        self.hooks.address.park();
        let address = self.hooks.address.get().to_owned();
        let host = self.host.filter(|_| self.can(Permission::Storage))?;
        Some(Request::StorageSet {
            key: format!("hook-url:{host}"),
            value: (!address.is_empty()).then_some(address),
        })
    }

    fn look(&mut self) -> Vec<Request> {
        if self.hooks.busy() {
            return Vec::new();
        }
        self.hooks.goal = Goal::Look;
        self.hook_step(Step::Look)
    }

    /// Suite du suivi, plus rapide pendant un déploiement.
    fn hooks_rest(&mut self) -> Vec<Request> {
        self.hooks.step = None;
        self.hooks.goal = Goal::Look;
        if !self.hooks.found().is_some_and(|r| r.running) {
            return Vec::new();
        }
        let active = self.hooks.stacks.iter().flatten().any(Linked::active);
        vec![Request::Timer {
            id: TIMER.into(),
            seconds: if active { FAST } else { SLOW },
        }]
    }

    pub(crate) fn hooks_timer(&mut self) -> Vec<Request> {
        if !self.hooks.open || self.tab != Tab::Compose || self.hooks.step.is_some() {
            return Vec::new();
        }
        self.look()
    }

    fn hook_command(&mut self, command: Command) -> Vec<Request> {
        if self.hooks.busy() || self.hooks.found().is_none() {
            return Vec::new();
        }
        self.error = None;
        self.notice = None;
        self.hooks.goal = Goal::Command;
        self.hook_step(Step::Exec(command))
    }

    fn hook_step(&mut self, step: Step) -> Vec<Request> {
        let Some(host) = self.host else {
            return Vec::new();
        };
        let id = self.next_id("hook");
        self.hooks.waiting = id.clone();
        self.hooks.step = Some(step.clone());
        let receiver = self.hooks.found().map(|r| r.id.clone()).unwrap_or_default();
        let mut body = None;
        let (method, path) = match step {
            // {"label":["roselet.hook"]}
            Step::Look => (
                "GET",
                format!("/containers/json?all=1&filters=%7B%22label%22%3A%5B%22{LABEL}%22%5D%7D"),
            ),
            Step::Inspect => ("GET", format!("/containers/{receiver}/json")),
            Step::Exec(command) => {
                let (args, input) = match &command {
                    Command::List => (vec!["list"], None),
                    Command::Runs(p) => (vec!["runs", p], None),
                    Command::Deploy(p) => (vec!["deploy", p], None),
                    Command::Renew(p) => (vec!["secret", p], None),
                    Command::Unlink(p) => (vec!["remove", p], None),
                    Command::Set(_, input) => (vec!["set"], Some(input)),
                };
                let mut cmd = vec!["roselet-hook"];
                cmd.extend(args);
                // Un terminal : sinon les sorties arriveraient mêlées à des en-têtes binaires.
                let mut config =
                    json!({"AttachStdout": true, "AttachStderr": true, "Tty": true, "Cmd": cmd});
                if let Some(input) = input {
                    config["Env"] = json!([format!("ROSELET_HOOK_INPUT={input}")]);
                }
                body = Some(config.to_string());
                ("POST", format!("/containers/{receiver}/exec"))
            }
            Step::Image => ("GET", format!("/images/{IMAGE}/json")),
            Step::Pull => {
                let pull = Pull::new(IMAGE, host, id);
                let request = pull.request();
                self.hooks.pull = Some(pull);
                return vec![request];
            }
            // Le temps de finir proprement : un déploiement en cours est noté « interrompu ».
            Step::Stop => ("POST", format!("/containers/{receiver}/stop?t=10")),
            Step::Remove => ("DELETE", format!("/containers/{receiver}?force=1")),
            Step::Create => {
                body = Some(container(&self.hooks.setup).to_string());
                ("POST", format!("/containers/create?name={NAME}"))
            }
            Step::Start => ("POST", format!("/containers/{receiver}/start")),
            // Lancées par leur propre fonction.
            Step::Env | Step::Run(_) => return Vec::new(),
        };
        vec![Request::Docker {
            id,
            host,
            method: method.into(),
            path,
            body,
        }]
    }

    fn hook_failed(&mut self, reason: String) -> Vec<Request> {
        let goal = self.hooks.goal;
        self.hooks.step = None;
        self.hooks.goal = Goal::Look;
        self.error = Some(reason);
        // Le conteneur a pu changer avant l'échec.
        if matches!(goal, Goal::Install | Goal::Uninstall) {
            return self.look();
        }
        Vec::new()
    }

    /// Réponse à l'étape en cours ; `None` = pas pour cette page.
    pub(crate) fn hooks_reply(
        &mut self,
        id: &str,
        reply: Result<(u16, &str), &str>,
    ) -> Option<Vec<Request>> {
        if self.hooks.waiting != id || id.is_empty() {
            return None;
        }
        let step = self.hooks.step.clone()?;
        self.hooks.waiting.clear();
        let (code, body) = match reply {
            Ok(reply) => reply,
            Err(reason) => {
                let reason = if step == Step::Env {
                    format!(
                        "{} {reason}",
                        self.tr(
                            "Le .env actuel n'a pas pu être lu :",
                            "The current .env could not be read:"
                        )
                    )
                } else {
                    reason.to_owned()
                };
                return Some(self.hook_failed(reason));
            }
        };
        let good = (200..300).contains(&code) || code == 304;
        let json: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        let next = match step {
            Step::Image if code == 404 => Step::Pull,
            // Disparu entre-temps : c'est ce qu'on voulait.
            Step::Stop | Step::Remove if code == 404 => self.after_removal(&step),
            Step::Inspect | Step::Exec(Command::List) if code == 404 => {
                self.hooks.receiver = Some(None);
                self.hooks.step = None;
                return Some(Vec::new());
            }
            _ if !good => {
                let reason = format!("HTTP {code} : {}", daemon_message(body));
                return Some(self.hook_failed(reason));
            }
            Step::Look => {
                let all = json.as_array().map(Vec::as_slice).unwrap_or_default();
                let known = |c: &&Value| c["Id"].as_str().is_some_and(is_safe_name);
                let running = all.iter().filter(known).find(|c| c["State"] == "running");
                let Some(found) = running.or_else(|| all.iter().find(known)) else {
                    self.hooks.receiver = Some(None);
                    self.hooks.stacks = None;
                    self.hooks.setting = false;
                    self.hooks.step = None;
                    return Some(Vec::new());
                };
                self.hooks.receiver = Some(Some(Receiver {
                    id: found["Id"].as_str().unwrap_or_default().to_owned(),
                    image: found["Image"].as_str().unwrap_or_default().to_owned(),
                    running: found["State"] == "running",
                }));
                Step::Inspect
            }
            Step::Inspect => {
                let running = json["State"]["Running"] == true;
                if let Some(Some(receiver)) = &mut self.hooks.receiver {
                    receiver.running = running;
                    if let Some(image) = json["Config"]["Image"].as_str() {
                        receiver.image = image.to_owned();
                    }
                }
                // Réglages en cours de modification : gardés.
                if !self.hooks.setting {
                    self.hooks.setup = setup_of(&json);
                }
                if !running {
                    self.hooks.stacks = None;
                    self.hooks.step = None;
                    return Some(Vec::new());
                }
                Step::Exec(Command::List)
            }
            Step::Exec(command) => {
                let Some(exec) = json["Id"].as_str().filter(|e| is_safe_name(e)) else {
                    return Some(self.hook_failed("?".into()));
                };
                let path = format!("/exec/{exec}/start");
                let id = self.next_id("hook");
                self.hooks.waiting = id.clone();
                self.hooks.step = Some(Step::Run(command));
                return self.host.map(|host| {
                    vec![Request::Docker {
                        id,
                        host,
                        method: "POST".into(),
                        path,
                        body: Some(json!({"Detach": false, "Tty": true}).to_string()),
                    }]
                });
            }
            Step::Run(command) => return Some(self.command_done(command, body)),
            Step::Image => self.replace_step(),
            Step::Stop | Step::Remove => self.after_removal(&step),
            Step::Create => {
                let Some(id) = json["Id"].as_str().filter(|id| is_safe_name(id)) else {
                    return Some(self.hook_failed("?".into()));
                };
                self.hooks.receiver = Some(Some(Receiver {
                    id: id.to_owned(),
                    image: IMAGE.into(),
                    running: false,
                }));
                Step::Start
            }
            Step::Start => {
                self.hooks.setting = false;
                self.notice = Some(self.tr("Récepteur démarré.", "Receiver started.").into());
                self.hooks.goal = Goal::Look;
                Step::Look
            }
            Step::Env | Step::Pull => return Some(Vec::new()),
        };
        Some(self.hook_step(next))
    }

    /// L'image est là : l'ancien récepteur laisse la place (son port et son nom).
    fn replace_step(&self) -> Step {
        if self.hooks.found().is_some() {
            Step::Stop
        } else {
            Step::Create
        }
    }

    fn after_removal(&mut self, step: &Step) -> Step {
        if *step == Step::Stop {
            return Step::Remove;
        }
        self.hooks.receiver = Some(None);
        self.hooks.stacks = None;
        if self.hooks.goal == Goal::Install {
            return Step::Create;
        }
        self.notice = Some(self.tr("Récepteur supprimé.", "Receiver removed.").into());
        self.hooks.goal = Goal::Look;
        Step::Look
    }

    fn hook_problem(&self, code: &str, detail: &str) -> String {
        match code {
            "project" => self.tr(
                "Nom de stack : minuscules, chiffres, « - » et « _ », 63 au plus.",
                "Stack name: lowercase letters, digits, \u{201c}-\u{201d} and \u{201c}_\u{201d}, 63 at most.",
            ),
            "repo" => self.tr(
                "Dépôt : une adresse sans mot de passe, comme https://github.com/moi/mon-site ou git@github.com:moi/mon-site.git.",
                "Repository: an address without a password, such as https://github.com/me/my-site or git@github.com:me/my-site.git.",
            ),
            "branch" => self.tr("Nom de branche invalide.", "Invalid branch name."),
            "missing" => return format!(
                "{} {}",
                self.tr(
                    "Les fichiers compose de cette stack ne sont pas sur le serveur : l'outil qui l'a créée les garde sans doute dans son conteneur. Utilisez son propre webhook, ou reliez la stack à un dépôt Git.",
                    "The compose files of this stack are not on the server: the tool that made it probably keeps them in its container. Use its own webhook, or link the stack to a Git repository.",
                ),
                detail.chars().take(300).collect::<String>()
            ),
            "file" if self.hooks.link.as_ref().is_some_and(|l| l.images) => self.tr(
                "Les fichiers compose de cette stack ne peuvent pas être utilisés : il faut leur chemin complet, en .yml ou .yaml, dans un dossier du serveur.",
                "The compose files of this stack cannot be used: they need a full path, ending in .yml or .yaml, in a folder of the server.",
            ),
            "file" => self.tr(
                "Fichiers compose : leur chemin dans le dépôt, en .yml ou .yaml.",
                "Compose files: their path inside the repository, ending in .yml or .yaml.",
            ),
            "env" => self.tr("Le .env est trop grand.", "The .env is too large."),
            "too_many" => self.tr("Trop de stacks reliées.", "Too many linked stacks."),
            "unknown" => self.tr(
                "Cette stack n'est plus reliée.",
                "This stack is not linked any more.",
            ),
            _ => return detail.chars().take(300).collect(),
        }
        .into()
    }

    fn command_done(&mut self, command: Command, body: &str) -> Vec<Request> {
        let secret = matches!(command, Command::Set(..) | Command::Renew(_));
        let Some(json) = answer(body) else {
            // Une réponse coupée pourrait contenir le secret : jamais montrée.
            let said: String = if secret {
                String::new()
            } else {
                body.trim().chars().take(300).collect()
            };
            let reason = format!(
                "{} {said}",
                self.tr(
                    "Le récepteur n'a pas répondu comme prévu.",
                    "The receiver did not answer as expected."
                )
            );
            return self.hook_failed(reason.trim().to_owned());
        };
        if let Some(code) = json["error"].as_str() {
            let reason = self.hook_problem(code, json["detail"].as_str().unwrap_or(code));
            return self.hook_failed(reason);
        }
        self.hooks.goal = Goal::Look;
        match command {
            Command::List => {
                let stacks = json["stacks"].as_array().into_iter().flatten();
                self.hooks.stacks = Some(stacks.filter_map(Linked::read).collect());
                let mut requests = self.open_wanted();
                // L'historique ouvert suit les déploiements en cours.
                if let Some(past) = &self.hooks.past {
                    let project = past.project.clone();
                    requests.extend(self.hook_step(Step::Exec(Command::Runs(project))));
                } else {
                    requests.extend(self.hooks_rest());
                }
                requests
            }
            Command::Runs(project) => {
                if let Some(past) = self.hooks.past.as_mut().filter(|p| p.project == project) {
                    let runs = json["runs"].as_array().into_iter().flatten();
                    past.runs = Some(runs.filter_map(Run::read).collect());
                }
                self.hooks_rest()
            }
            Command::Deploy(_) => {
                self.notice = Some(self.tr("Déploiement demandé.", "Deployment asked.").into());
                self.hook_step(Step::Look)
            }
            Command::Unlink(_) => {
                self.hooks.past = None;
                self.notice = Some(self.tr("Stack déliée.", "Stack unlinked.").into());
                self.hook_step(Step::Look)
            }
            Command::Renew(project) => {
                let repo = self.hooks.linked(&project).map(|s| s.repo.clone());
                self.hooks.reveal = Some(Reveal {
                    project,
                    repo: repo.unwrap_or_default(),
                    secret: json["secret"].as_str().map(str::to_owned),
                    key: None,
                });
                self.hook_step(Step::Look)
            }
            Command::Set(project, _) => {
                let link = self.hooks.link.take().filter(|l| !l.images);
                let old = self.hooks.linked(&project).and_then(|s| s.key.clone());
                let key = json["key"].as_str().map(str::to_owned);
                let reveal = Reveal {
                    project,
                    repo: link.map(|l| l.repo.get().to_owned()).unwrap_or_default(),
                    secret: json["secret"].as_str().map(str::to_owned),
                    key: key.filter(|key| old.as_ref() != Some(key)),
                };
                if reveal.secret.is_some() || reveal.key.is_some() {
                    self.hooks.reveal = Some(reveal);
                } else {
                    self.notice = Some(self.tr("Réglages enregistrés.", "Settings saved.").into());
                }
                self.hook_step(Step::Look)
            }
        }
    }

    /// Venu de la page d'une stack : ses réglages si elle est reliée, sinon le formulaire.
    fn open_wanted(&mut self) -> Vec<Request> {
        match self.hooks.wanted.take() {
            Some(project) if self.hooks.link.is_none() => self.open_link(Some(project)),
            _ => Vec::new(),
        }
    }

    /// Fichiers compose d'une stack en place, tels que Docker les donne.
    fn image_files(&self, project: &str) -> Option<Vec<String>> {
        let project = self.projects.iter().find(|p| p.name == project)?;
        let files = self.file_sets(project).into_iter().next()?;
        (!files.is_empty()).then_some(files)
    }

    fn open_link(&mut self, project: Option<String>) -> Vec<Request> {
        // Un récepteur plus ancien ne connaît pas tous ces réglages.
        if self.hooks.found().is_some_and(|r| r.image != IMAGE) {
            self.error = Some(
                self.tr(
                    "Mettez d'abord le récepteur à jour, avec le bouton plus bas.",
                    "Update the receiver first, with the button below.",
                )
                .into(),
            );
            return Vec::new();
        }
        let known = project.as_ref().and_then(|p| self.hooks.linked(p)).cloned();
        self.seq += 1;
        let field = |text: &str| Field::new(text);
        self.hooks.link = Some(match known {
            Some(stack) => Link {
                edit: true,
                stack: None,
                name: field(&stack.project),
                images: stack.images,
                paths: self
                    .image_files(&stack.project)
                    .unwrap_or_else(|| stack.files.clone()),
                private: address::is_ssh(&stack.repo),
                repo: field(&stack.repo),
                branch: field(&stack.branch),
                files: field(&stack.files.join(", ")),
                every: stack.every,
                build: stack.build,
                pull: stack.pull,
                env: EnvChoice::Keep,
                env_text: String::new(),
                editor: self.seq,
                binds: None,
                understood: false,
            },
            None => Link {
                edit: false,
                stack: None,
                name: Field::default(),
                images: false,
                paths: Vec::new(),
                private: false,
                repo: Field::default(),
                branch: field("main"),
                files: Field::default(),
                every: 0,
                build: false,
                pull: false,
                env: EnvChoice::Keep,
                env_text: String::new(),
                editor: self.seq,
                binds: None,
                understood: false,
            },
        });
        match project {
            Some(project) => self.choose_link_stack(Some(project)),
            None => Vec::new(),
        }
    }

    /// Stack en place à reprendre : ses dossiers sont lus pour prévenir de ce qui va changer.
    fn choose_link_stack(&mut self, project: Option<String>) -> Vec<Request> {
        let project = project.filter(|p| self.projects.iter().any(|known| known.name == *p));
        let copy = project.as_ref().is_some_and(|p| self.env_of(p).is_some());
        let paths = project.as_ref().and_then(|p| self.image_files(p));
        let Some(link) = self.hooks.link.as_mut().filter(|l| !l.edit) else {
            return Vec::new();
        };
        link.stack = project.clone();
        link.images &= project.is_some();
        link.paths = paths.unwrap_or_default();
        link.binds = None;
        link.understood = false;
        link.env = if copy {
            EnvChoice::Copy
        } else {
            EnvChoice::Keep
        };
        let Some(project) = project else {
            return Vec::new();
        };
        // {"label":["com.docker.compose.project=NOM"]} ; le nom a été vérifié.
        let path = format!(
            "/containers/json?all=1&filters=%7B%22label%22%3A%5B%22com.docker.compose.project%3D{project}%22%5D%7D"
        );
        self.call("hook-binds", "GET", path).into_iter().collect()
    }

    /// Réponses hors de la suite d'étapes ; `None` = pas pour cette page.
    pub(crate) fn hooks_read(&mut self, purpose: &str, json: &Value) -> Option<Vec<Request>> {
        match purpose {
            "hook-networks" => {
                self.hooks.networks = json
                    .as_array()
                    .into_iter()
                    .flatten()
                    // Sans accès à l'extérieur, le récepteur ne lirait aucun dépôt.
                    .filter(|n| n["Internal"] != true && n["Driver"] == "bridge")
                    .filter_map(|n| n["Name"].as_str())
                    .filter(|name| *name != "bridge" && is_container_ref(name))
                    .map(str::to_owned)
                    .collect();
                self.hooks.networks.sort();
            }
            "hook-binds" => {
                let link = self.hooks.link.as_mut()?;
                let stack = link.stack.clone().unwrap_or_default();
                let checkout = format!("{}/stacks/{stack}", self.hooks.setup.dir.get());
                link.binds = Some(binds_of(json, &checkout));
            }
            _ => return None,
        }
        Some(Vec::new())
    }

    /// Vérifie le formulaire ; `Err` = ce qui ne va pas.
    fn link_settings(&self, env: Option<&str>) -> Result<(String, String), String> {
        let problem = |code: &str| Err(self.hook_problem(code, code));
        let Some(link) = &self.hooks.link else {
            return Err(String::new());
        };
        let project = match &link.stack {
            Some(stack) => stack.as_str(),
            None => link.name.get(),
        };
        if !is_project_name(project) || project.len() > 63 {
            return problem("project");
        }
        let taken = self.projects.iter().any(|p| p.name == project);
        if !link.edit && link.stack.is_none() && taken {
            return Err(self
                .tr(
                    "Une stack porte déjà ce nom : choisissez-la dans la liste.",
                    "A stack already has this name: choose it in the list.",
                )
                .into());
        }
        if !link.edit && self.hooks.linked(project).is_some() {
            return Err(self
                .tr(
                    "Cette stack est déjà reliée : ouvrez ses réglages.",
                    "This stack is already linked: open its settings.",
                )
                .into());
        }
        if link.images {
            let input = json!({
                "project": project, "repo": "", "branch": "", "files": link.paths,
                "every": link.every, "images": true,
            });
            return Ok((project.to_owned(), input.to_string()));
        }
        if !address::is_repo(link.repo.get()) {
            return problem("repo");
        }
        if link.branch.get().is_empty() {
            return problem("branch");
        }
        let files: Vec<&str> = link
            .files
            .get()
            .split(',')
            .map(str::trim)
            .filter(|f| !f.is_empty())
            .collect();
        if !files
            .iter()
            .all(|f| f.ends_with(".yml") || f.ends_with(".yaml"))
        {
            return problem("file");
        }
        let mut input = json!({
            "project": project, "repo": link.repo.get(), "branch": link.branch.get(),
            "files": files, "every": link.every, "build": link.build, "pull": link.pull,
        });
        if let Some(env) = env {
            input["env"] = json!(env);
        }
        let input = input.to_string();
        if input.len() > MAX_INPUT {
            return problem("env");
        }
        Ok((project.to_owned(), input))
    }

    fn save_link(&mut self) -> Vec<Request> {
        if self.hooks.busy() {
            return Vec::new();
        }
        // Adresse publique tapée après avoir coché « Dépôt privé ».
        if let Some(link) = self.hooks.link.as_mut().filter(|l| l.private)
            && let Some(repo) = address::to_ssh(link.repo.get())
        {
            link.repo = Field::new(repo);
        }
        let Some(link) = &self.hooks.link else {
            return Vec::new();
        };
        let (choice, written) = (link.env, link.env_text.clone());
        let env = (choice == EnvChoice::Write).then_some(written.as_str());
        let (project, input) = match self.link_settings(env) {
            Ok(settings) => settings,
            Err(problem) => {
                self.error = Some(problem);
                return Vec::new();
            }
        };
        if choice == EnvChoice::Copy
            && !link.images
            && let Some(file) = self.env_of(&project)
            && let Some(host) = self.host
        {
            self.error = None;
            self.notice = None;
            let id = self.next_id("hook");
            self.hooks.waiting = id.clone();
            self.hooks.goal = Goal::Command;
            self.hooks.step = Some(Step::Env);
            return vec![Request::StackRead {
                id,
                host,
                project,
                file,
            }];
        }
        self.hook_command(Command::Set(project, input))
    }

    /// Le `.env` de la stack en place ; `None` = pas demandé par cette page.
    pub(crate) fn hooks_env(&mut self, id: &str, content: Option<&str>) -> Option<Vec<Request>> {
        if self.hooks.step != Some(Step::Env) || self.hooks.waiting != id {
            return None;
        }
        self.hooks.waiting.clear();
        self.hooks.step = None;
        self.hooks.goal = Goal::Look;
        // Pas de `.env` : rien à reprendre.
        Some(match self.link_settings(content) {
            Ok((project, input)) => self.hook_command(Command::Set(project, input)),
            Err(problem) => self.hook_failed(problem),
        })
    }

    pub(crate) fn hooks_pull(&mut self, id: &str, data: &str) -> bool {
        match self.hooks.pull.as_mut().filter(|p| p.id == id) {
            Some(pull) => {
                pull.feed(data);
                true
            }
            None => false,
        }
    }

    pub(crate) fn hooks_pull_ended(
        &mut self,
        id: &str,
        error: Option<&str>,
    ) -> Option<Vec<Request>> {
        self.hooks.pull.as_ref().filter(|p| p.id == id)?;
        let mut pull = self.hooks.pull.take()?;
        self.hooks.waiting.clear();
        Some(match pull.end(error, self.english) {
            Ok(()) => {
                let next = self.replace_step();
                self.hook_step(next)
            }
            Err(reason) => self.hook_failed(reason),
        })
    }

    fn install(&mut self) -> Vec<Request> {
        if self.hooks.busy() {
            return Vec::new();
        }
        let setup = &self.hooks.setup;
        let port = setup.port.get().parse::<u16>().is_ok_and(|p| p > 0);
        let problem = if !is_folder(setup.dir.get()) {
            Some(self.tr(
                "Dossier : un chemin complet comme /opt/roselet-hook.",
                "Folder: a full path such as /opt/roselet-hook.",
            ))
        } else if setup.reach != Reach::Closed && !port {
            Some(self.tr(
                "Port : un nombre de 1 à 65535.",
                "Port: a number from 1 to 65535.",
            ))
        } else {
            None
        };
        if let Some(problem) = problem {
            self.error = Some(problem.into());
            return Vec::new();
        }
        self.error = None;
        self.notice = None;
        self.hooks.goal = Goal::Install;
        self.hook_step(Step::Image)
    }

    pub(crate) fn hooks_ui(&mut self, event: &UiEvent) -> Option<Vec<Request>> {
        if let UiEvent::Select { id, .. } = event
            && id == "host"
            && self.hooks.installing()
        {
            // Changer d'hôte laisserait le serveur sans récepteur.
            self.error = Some(
                self.tr(
                    "L'installation du récepteur se termine : changez d'hôte ensuite.",
                    "The receiver is being installed: change the host afterwards.",
                )
                .into(),
            );
            return Some(Vec::new());
        }
        if self.tab != Tab::Compose {
            return None;
        }
        if !self.hooks.open {
            let UiEvent::Click { id } = event else {
                return None;
            };
            return match id.as_str() {
                "hooks-open" => Some(self.open_hooks(None)),
                "hooks-link" => {
                    let name = self.stacks.open_name().map(str::to_owned);
                    Some(self.open_hooks(name))
                }
                _ => None,
            };
        }
        match event {
            UiEvent::Input { id, value } => {
                let hooks = &mut self.hooks;
                let field = match id.strip_prefix("hook:")? {
                    "dir" => &mut hooks.setup.dir,
                    "port" => &mut hooks.setup.port,
                    "address" => &mut hooks.address,
                    word => {
                        let link = hooks.link.as_mut()?;
                        match word {
                            "name" => &mut link.name,
                            "repo" => &mut link.repo,
                            "branch" => &mut link.branch,
                            "files" => &mut link.files,
                            _ if word.starts_with("env-") => {
                                link.env_text.clone_from(value);
                                return Some(Vec::new());
                            }
                            // Secret à copier : le modifier ici n'a aucun effet.
                            _ => return Some(Vec::new()),
                        }
                    }
                };
                field.set(value);
                Some(Vec::new())
            }
            UiEvent::Submit { id } if id.starts_with("hook:") => {
                self.hooks.park();
                Some(if id == "hook:address" {
                    self.save_address().into_iter().collect()
                } else {
                    Vec::new()
                })
            }
            UiEvent::Toggle { id, value } => {
                self.hooks.park();
                let link = self.hooks.link.as_mut()?;
                match id.strip_prefix("hook:")? {
                    "build" => link.build = *value,
                    "pull" => link.pull = *value,
                    "understood" => link.understood = *value,
                    "private" => {
                        link.private = *value;
                        let repo = link.repo.get();
                        let changed = if *value {
                            address::to_ssh(repo)
                        } else {
                            address::to_https(repo)
                        };
                        if let Some(repo) = changed {
                            link.repo = Field::new(repo);
                        }
                    }
                    _ => return None,
                }
                Some(Vec::new())
            }
            UiEvent::Select { id, value } => {
                if id == "host" && self.stack_dirty() {
                    // La question des modifications se pose sur la page de la stack.
                    self.hooks.close();
                }
                let word = id.strip_prefix("hook:")?;
                self.hooks.park();
                Some(self.hook_select(word, value))
            }
            UiEvent::Row { id, row } => match id.as_str() {
                "hook-stacks" => Some(self.open_past(row)),
                "hook-runs" => {
                    let past = self.hooks.past.as_mut()?;
                    let at = row.parse().ok();
                    past.open = at.filter(|_| past.open != at);
                    Some(Vec::new())
                }
                _ => None,
            },
            UiEvent::Click { id } if id.starts_with("hook-") => {
                self.hooks.park();
                Some(self.hook_click(id))
            }
            _ => None,
        }
    }

    fn hook_select(&mut self, word: &str, value: &str) -> Vec<Request> {
        match word {
            "reach" => {
                let found = Reach::ALL
                    .into_iter()
                    .find(|r| self.reach_label(*r) == value);
                self.hooks.setup.reach = found.unwrap_or_default();
            }
            "network" => {
                let known = self.hooks.networks.iter().find(|n| *n == value);
                self.hooks.setup.network = known.cloned().unwrap_or_default();
            }
            "stack" => {
                let project = self.projects.iter().find(|p| p.name == value);
                let project = project.map(|p| p.name.clone());
                return self.choose_link_stack(project);
            }
            "source" => {
                let images = value == self.source_label(true);
                if let Some(link) = self.hooks.link.as_mut().filter(|l| !l.edit) {
                    link.images = images && link.stack.is_some();
                    if link.images && link.every < IMAGES_EVERY {
                        link.every = 0;
                    }
                }
            }
            "every" => {
                let choices = self.every_choices();
                let every = choices.into_iter().find(|e| self.every_label(*e) == value);
                if let (Some(link), Some(every)) = (&mut self.hooks.link, every) {
                    link.every = every;
                }
            }
            "env" => {
                let choices = self.env_choices();
                let env = choices.into_iter().find(|e| self.env_label(*e) == value);
                if let (Some(link), Some(env)) = (&mut self.hooks.link, env) {
                    link.env = env;
                }
            }
            _ => {}
        }
        Vec::new()
    }

    fn open_past(&mut self, project: &str) -> Vec<Request> {
        if self.hooks.linked(project).is_none() || self.hooks.busy() {
            return Vec::new();
        }
        self.hooks.past = Some(Past {
            project: project.to_owned(),
            runs: None,
            open: None,
        });
        self.hook_command(Command::Runs(project.to_owned()))
    }

    fn hook_click(&mut self, id: &str) -> Vec<Request> {
        self.notice = None;
        if let Some((word, project)) = id.split_once(':') {
            let project = project.to_owned();
            if self.hooks.linked(&project).is_none() {
                return Vec::new();
            }
            return match word {
                "hook-deploy" => self.hook_command(Command::Deploy(project)),
                "hook-past" => self.open_past(&project),
                "hook-edit" => {
                    self.error = None;
                    self.open_link(Some(project))
                }
                "hook-renew" => {
                    self.hooks.ask = Some(Ask::Renew(project));
                    Vec::new()
                }
                "hook-unlink" => {
                    self.hooks.ask = Some(Ask::Unlink(project));
                    Vec::new()
                }
                _ => Vec::new(),
            };
        }
        match id {
            "hook-close" => {
                self.error = None;
                self.hooks.ask = None;
                self.hooks.close();
                return self.refresh();
            }
            "hook-back" => {
                self.error = None;
                self.hooks.link = None;
                self.hooks.past = None;
                self.hooks.setting = false;
                let mut requests = Vec::new();
                // Un secret affiché n'a plus à rester en mémoire ; l'adresse tapée à côté, si.
                if self.hooks.reveal.take().is_some() {
                    requests.extend(self.save_address());
                }
                requests.extend(self.look());
                return requests;
            }
            "hook-install" => return self.install(),
            "hook-pull-cancel" => {
                return self
                    .hooks
                    .pull
                    .as_mut()
                    .map(Pull::cancel)
                    .into_iter()
                    .collect();
            }
            "hook-start" if !self.hooks.busy() && self.hooks.found().is_some() => {
                self.error = None;
                self.hooks.goal = Goal::Command;
                return self.hook_step(Step::Start);
            }
            "hook-setup" => self.hooks.setting = true,
            "hook-uninstall" => self.hooks.ask = Some(Ask::Uninstall),
            "hook-no" => self.hooks.ask = None,
            "hook-yes" => {
                if self.hooks.busy() {
                    return Vec::new();
                }
                match self.hooks.ask.take() {
                    Some(Ask::Uninstall) if self.hooks.found().is_some() => {
                        self.error = None;
                        self.hooks.goal = Goal::Uninstall;
                        return self.hook_step(Step::Stop);
                    }
                    Some(Ask::Unlink(project)) => {
                        return self.hook_command(Command::Unlink(project));
                    }
                    Some(Ask::Renew(project)) => {
                        return self.hook_command(Command::Renew(project));
                    }
                    _ => {}
                }
            }
            "hook-address-save" => {
                self.notice = Some(self.tr("Adresse enregistrée.", "Address saved.").into());
                return self.save_address().into_iter().collect();
            }
            "hook-link" => {
                self.error = None;
                return self.open_link(None);
            }
            "hook-link-save" => return self.save_link(),
            _ => {}
        }
        Vec::new()
    }
}
