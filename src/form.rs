//! Formulaire « Nouveau conteneur » et « Modifier et recréer » : champs, vérification, puis
//! corps de `POST /containers/create`. Rien ici ne parle à Docker.
//!
//! Pour recréer, tout ce que le formulaire ne montre pas est repris de l'ancien conteneur ;
//! ce qui venait de SON image est retiré, pour que la nouvelle image donne ses propres
//! valeurs (PATH, commande, étiquettes…).

use roselet_plugin_sdk::api::{ButtonStyle, Icon, TextStyle, Tone, View};
use roselet_plugin_sdk::view::{card, muted, row, text};
use serde_json::{Map, Value, json};

use crate::{action, caption, is_container_ref, is_safe_name, short};

/// Lignes au plus dans chaque liste (ports, variables, montages).
const MAX_LINES: usize = 200;
pub const RESTARTS: [&str; 4] = ["no", "always", "unless-stopped", "on-failure"];
/// Docker refuse une limite plus basse.
const MIN_MEMORY: i64 = 6 * 1024 * 1024;

/// Champ de texte. `shown` est la valeur donnée à Roselet : elle ne suit pas la frappe
/// (sinon une frappe rapide perdrait des lettres).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Field {
    typed: String,
    shown: String,
}

impl Field {
    pub fn new(value: impl Into<String>) -> Self {
        let typed = value.into();
        Self {
            shown: typed.clone(),
            typed,
        }
    }

    pub fn get(&self) -> &str {
        self.typed.trim()
    }

    /// Valeur à donner à Roselet pour ce champ.
    pub fn shown(&self) -> &str {
        &self.shown
    }

    pub fn set(&mut self, value: &str) {
        self.typed = value.to_owned();
    }

    /// Texte tapé, pas encore enregistré.
    pub fn is_changed(&self) -> bool {
        self.typed != self.shown
    }

    /// Le champ quitte l'écran : il reviendra avec le texte tapé.
    pub fn park(&mut self) {
        self.shown = self.typed.clone();
    }

    pub fn view(&self, id: String, placeholder: &str) -> View {
        View::Input {
            id,
            value: self.shown.clone(),
            placeholder: placeholder.into(),
        }
    }
}

/// Ligne d'une liste. Son numéro ne change jamais : retirer une ligne ne décale pas le texte
/// tapé dans les autres.
#[derive(Debug, Clone, Default)]
struct Line {
    key: u64,
    name: Field,
    value: Field,
    /// Valeur d'origine d'une variable, masquée tant qu'on ne demande pas à la voir.
    kept: Option<String>,
}

/// Conteneur remplacé.
#[derive(Debug, Clone)]
pub struct Old {
    pub id: String,
    pub name: String,
    pub running: bool,
    pub project: String,
}

#[derive(Debug, Clone)]
struct Base {
    old: Old,
    config: Value,
    host: Value,
    /// Réseau donné à la création, puis réseaux à rejoindre ensuite (identifiant, réglages).
    first: Option<(String, Value)>,
    others: Vec<(String, Value)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum List {
    Ports,
    Env,
    Mounts,
}

impl List {
    const ALL: [(List, &'static str); 3] = [
        (Self::Ports, "port"),
        (Self::Env, "env"),
        (Self::Mounts, "mount"),
    ];
}

#[derive(Debug, Clone, Default)]
pub struct Form {
    english: bool,
    base: Option<Base>,
    name: Field,
    image: Field,
    command: Field,
    memory: Field,
    cpus: Field,
    restart: String,
    network: String,
    pub networks: Vec<String>,
    ports: Vec<Line>,
    env: Vec<Line>,
    mounts: Vec<Line>,
    /// Variables sans « = » : elles retirent une variable de l'image. Gardées telles quelles.
    unset: Vec<String>,
    last_key: u64,
    pub errors: Vec<String>,
}

/// Ce qu'il faut demander à Docker.
#[derive(Debug, Clone)]
pub struct Plan {
    pub name: String,
    pub image: String,
    pub body: Value,
    pub others: Vec<(String, Value)>,
    pub old: Option<Old>,
}

impl Form {
    pub fn new(english: bool) -> Self {
        Self {
            english,
            restart: "unless-stopped".into(),
            network: "bridge".into(),
            ..Self::default()
        }
    }

    /// Formulaire rempli depuis `GET /containers/{id}/json` et l'image du conteneur
    /// (`GET /images/{id}/json`, `Null` si elle n'existe plus). Une erreur dit pourquoi ce
    /// conteneur ne peut pas être recréé.
    pub fn recreate(english: bool, inspect: &Value, image: &Value) -> Result<Self, String> {
        let mut form = Self::new(english);
        let id = inspect["Id"].as_str().unwrap_or_default().to_owned();
        let name = inspect["Name"]
            .as_str()
            .unwrap_or_default()
            .trim_start_matches('/')
            .to_owned();
        if !is_safe_name(&id) || !is_container_ref(&name) {
            return Err(form
                .tr("Réponse de Docker illisible.", "Unreadable Docker answer.")
                .into());
        }
        let mut config = inspect["Config"].clone();
        let mut host = inspect["HostConfig"].clone();
        if !config.is_object() || !host.is_object() {
            return Err(form
                .tr("Réponse de Docker illisible.", "Unreadable Docker answer.")
                .into());
        }
        if host["AutoRemove"].as_bool() == Some(true) {
            return Err(form
                .tr(
                    "Ce conteneur se supprime dès qu'il s'arrête (--rm) : impossible de revenir en arrière en cas d'échec, il n'est donc pas recréé ici.",
                    "This container removes itself as soon as it stops (--rm): there would be no way back after a failure, so it is not recreated here.",
                )
                .into());
        }
        without_image_defaults(&mut config, &image["Config"]);
        // Nom d'hôte donné par défaut = ancien identifiant : le nouveau aura le sien.
        if config["Hostname"].as_str() == Some(short(&id)) {
            remove(&mut config, "Hostname");
        }
        let mode = host["NetworkMode"].as_str().unwrap_or("default").to_owned();
        if mode.starts_with("container:") {
            remove(&mut config, "Hostname");
            remove(&mut config, "ExposedPorts");
        }
        // Docker rend « /db:/web/alias » et attend « db:alias ».
        if let Some(links) = host["Links"].as_array_mut() {
            for link in links {
                if let Some((from, to)) = link.as_str().and_then(|l| l.split_once(':')) {
                    let alias = to.rsplit('/').next().unwrap_or(to);
                    *link = json!(format!("{}:{alias}", from.trim_start_matches('/')));
                }
            }
        }
        let (first, others) = networks_of(inspect, &mode, &id);

        form.name = Field::new(name.clone());
        form.image = Field::new(config["Image"].as_str().unwrap_or_default());
        form.command = Field::new(join_command(&config["Cmd"]));
        form.restart = Some(host["RestartPolicy"]["Name"].as_str().unwrap_or_default())
            .filter(|r| !r.is_empty())
            .unwrap_or("no")
            .to_owned();
        form.memory = Field::new(memory_text(host["Memory"].as_i64().unwrap_or(0)));
        form.cpus = Field::new(cpus_text(&host));
        let ports = port_lines(&host["PortBindings"]);
        let binds = binds_of(inspect);
        let env: Vec<&str> = strings(&config["Env"]).collect();
        // Une ligne laissée de côté serait perdue à la recréation : plutôt refuser.
        if ports.len().max(binds.len()).max(env.len()) > MAX_LINES {
            return Err(if english {
                format!(
                    "More than {MAX_LINES} ports, volumes or variables: recreate it from a terminal or its compose file."
                )
            } else {
                format!(
                    "Plus de {MAX_LINES} ports, volumes ou variables : à recréer depuis un terminal ou son fichier compose."
                )
            });
        }
        for port in ports {
            form.add(List::Ports, Field::new(port), None);
        }
        for bind in binds {
            form.add(List::Mounts, Field::new(bind), None);
        }
        for variable in env {
            match variable.split_once('=') {
                Some((name, value)) => {
                    form.add(List::Env, Field::new(name), Some(value.to_owned()));
                }
                None => form.unset.push(variable.to_owned()),
            }
        }
        form.base = Some(Base {
            old: Old {
                id,
                name,
                running: inspect["State"]["Running"].as_bool() == Some(true),
                project: config["Labels"]["com.docker.compose.project"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            },
            config,
            host,
            first,
            others,
        });
        Ok(form)
    }

    fn tr<'a>(&self, fr: &'a str, en: &'a str) -> &'a str {
        if self.english { en } else { fr }
    }

    fn list(&mut self, list: List) -> &mut Vec<Line> {
        match list {
            List::Ports => &mut self.ports,
            List::Env => &mut self.env,
            List::Mounts => &mut self.mounts,
        }
    }

    fn add(&mut self, list: List, name: Field, kept: Option<String>) {
        self.last_key += 1;
        let key = self.last_key;
        let lines = self.list(list);
        if lines.len() < MAX_LINES {
            lines.push(Line {
                key,
                name,
                value: Field::default(),
                kept,
            });
        }
    }

    /// Le formulaire quitte l'écran.
    pub fn park(&mut self) {
        for field in [
            &mut self.name,
            &mut self.image,
            &mut self.command,
            &mut self.memory,
            &mut self.cpus,
        ] {
            field.park();
        }
        for line in self
            .ports
            .iter_mut()
            .chain(&mut self.env)
            .chain(&mut self.mounts)
        {
            line.name.park();
            line.value.park();
        }
    }

    /// Texte tapé dans le champ `form:…`.
    pub fn input(&mut self, id: &str, value: &str) {
        let field = match id {
            "name" => &mut self.name,
            "image" => &mut self.image,
            "command" => &mut self.command,
            "memory" => &mut self.memory,
            "cpus" => &mut self.cpus,
            _ => {
                let mut parts = id.split(':');
                let (Some(word), Some(part), Some(key)) =
                    (parts.next(), parts.next(), parts.next())
                else {
                    return;
                };
                let Some((list, _)) = List::ALL.into_iter().find(|(_, w)| *w == word) else {
                    return;
                };
                let Some(line) = self
                    .list(list)
                    .iter_mut()
                    .find(|l| l.key.to_string() == key)
                else {
                    return;
                };
                if part == "name" {
                    &mut line.name
                } else {
                    &mut line.value
                }
            }
        };
        field.set(value);
    }

    pub fn select(&mut self, id: &str, value: &str) {
        match id {
            "restart" if RESTARTS.contains(&value) => self.restart = value.into(),
            "network" if self.networks.iter().any(|n| n == value) => self.network = value.into(),
            _ => {}
        }
    }

    /// Boutons des listes : `add:<liste>`, `del:<liste>:<n>`, `see:env:<n>`.
    pub fn click(&mut self, id: &str) {
        let mut parts = id.split(':');
        let (Some(verb), Some(word)) = (parts.next(), parts.next()) else {
            return;
        };
        let key = parts.next().unwrap_or_default();
        let Some((list, _)) = List::ALL.into_iter().find(|(_, w)| *w == word) else {
            return;
        };
        match verb {
            "add" => self.add(list, Field::default(), None),
            "del" => self.list(list).retain(|l| l.key.to_string() != key),
            "see" => {
                if let Some(line) = self.env.iter_mut().find(|l| l.key.to_string() == key)
                    // Trop longue pour un champ : elle reste masquée, et gardée.
                    && line.kept.as_ref().is_some_and(|k| k.len() < 32_000)
                    && let Some(kept) = line.kept.take()
                {
                    line.value = Field::new(kept);
                }
            }
            _ => {}
        }
    }

    pub fn old(&self) -> Option<&Old> {
        self.base.as_ref().map(|b| &b.old)
    }

    /// Vérifie les champs et prépare la demande ; toutes les erreurs sont données d'un coup.
    pub fn plan(&self) -> Result<Plan, Vec<String>> {
        let mut errors = Vec::new();
        let (mut config, mut host) = match &self.base {
            Some(base) => (base.config.clone(), base.host.clone()),
            None => (json!({}), json!({})),
        };

        let name = self.name.get().to_owned();
        if !is_container_ref(&name) || name.len() < 2 {
            errors.push(
                self.tr(
                    "Nom : lettres, chiffres, « _ », « . » et « - », deux caractères au moins.",
                    "Name: letters, digits, \u{201c}_\u{201d}, \u{201c}.\u{201d} and \u{201c}-\u{201d}, at least two characters.",
                )
                .to_owned(),
            );
        }
        let image = self.image.get().to_owned();
        if !is_image_ref(&image) {
            errors.push(
                self.tr(
                    "Image : un nom comme « nginx:1.27 » ou « ghcr.io/equipe/app:2.4 ».",
                    "Image: a name such as \u{201c}nginx:1.27\u{201d} or \u{201c}ghcr.io/team/app:2.4\u{201d}.",
                )
                .to_owned(),
            );
        }
        config["Image"] = json!(image);

        if self.command.get() != join_command(&config["Cmd"]) {
            match split_command(self.command.get()) {
                Some(words) if words.is_empty() => remove(&mut config, "Cmd"),
                Some(words) => config["Cmd"] = json!(words),
                None => errors.push(
                    self.tr(
                        "Commande : un guillemet n'est pas refermé.",
                        "Command: a quote is not closed.",
                    )
                    .to_owned(),
                ),
            }
        }

        let mut env: Vec<String> = self.unset.clone();
        for line in &self.env {
            let name = line.name.get();
            // La valeur garde ses espaces ; vide et jamais montrée = inchangée.
            let value = match &line.kept {
                Some(kept) if line.value.typed.is_empty() => kept,
                _ => &line.value.typed,
            };
            if name.is_empty() && value.is_empty() {
                continue;
            }
            if name.is_empty() || name.contains('=') || name.chars().any(char::is_control) {
                errors.push(format!(
                    "{} « {name} »",
                    self.tr("Nom de variable invalide :", "Invalid variable name:")
                ));
                continue;
            }
            env.push(format!("{name}={value}"));
        }
        config["Env"] = json!(env);

        let mut bindings = Map::new();
        for line in &self.ports {
            if line.name.get().is_empty() {
                continue;
            }
            let Some(port) = parse_port(line.name.get()) else {
                errors.push(format!(
                    "{} « {} » ({})",
                    self.tr("Port invalide :", "Invalid port:"),
                    line.name.get(),
                    self.tr("exemple", "example") // même forme que `docker run -p`
                        .to_owned()
                        + " 8080:80, 127.0.0.1:5432:5432, 53:53/udp"
                ));
                continue;
            };
            if !config["ExposedPorts"].is_object() {
                config["ExposedPorts"] = json!({});
            }
            config["ExposedPorts"][&port.container] = json!({});
            bindings
                .entry(port.container)
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .expect("liste")
                .push(json!({"HostIp": port.ip, "HostPort": port.host}));
        }
        host["PortBindings"] = Value::Object(bindings);

        let mut binds = Vec::new();
        for line in &self.mounts {
            let bind = line.name.get();
            if bind.is_empty() {
                continue;
            }
            if is_bind(bind) {
                binds.push(bind.to_owned());
            } else {
                errors.push(format!(
                    "{} « {bind} » ({} /srv/data:/data, volume:/data:ro)",
                    self.tr("Montage invalide :", "Invalid mount:"),
                    self.tr("exemple", "example")
                ));
            }
        }
        host["Binds"] = json!(binds);

        let old_restart = &host["RestartPolicy"];
        if old_restart["Name"].as_str() != Some(&self.restart) {
            host["RestartPolicy"] = json!({"Name": self.restart});
        }
        match limits(self.memory.get(), self.cpus.get(), &host, self.english) {
            Ok(limits) => {
                if let Some(memory) = limits.memory {
                    host["Memory"] = json!(memory);
                    host["MemorySwap"] = json!(limits.swap);
                    // Une réserve plus haute que la limite serait refusée.
                    if memory > 0 && host["MemoryReservation"].as_i64().unwrap_or(0) > memory {
                        host["MemoryReservation"] = json!(0);
                    }
                }
                if let Some(cpus) = limits.nano_cpus {
                    host["NanoCpus"] = json!(cpus);
                    // Deux façons d'écrire la même limite : Docker refuse les deux ensemble.
                    host["CpuQuota"] = json!(0);
                    host["CpuPeriod"] = json!(0);
                }
            }
            Err(more) => errors.extend(more),
        }

        if !errors.is_empty() {
            return Err(errors);
        }
        let mut others = Vec::new();
        let first = match &self.base {
            Some(base) => {
                others = base.others.clone();
                base.first.clone()
            }
            None => {
                host["NetworkMode"] = json!(self.network);
                None
            }
        };
        let mut body = config;
        body["HostConfig"] = host;
        if let Some((name, settings)) = first {
            body["NetworkingConfig"] = json!({"EndpointsConfig": {name: settings}});
        }
        Ok(Plan {
            name,
            image,
            body,
            others,
            old: self.old().cloned(),
        })
    }

    pub fn view(&self) -> View {
        let field = |label: &str, input: View| View::Column {
            children: vec![caption(label), input],
        };
        let id = |word: &str| format!("form:{word}");
        let mut out = vec![View::Bar {
            start: vec![
                action(
                    "form-cancel",
                    Icon::Back,
                    self.tr("Retour sans rien changer", "Back without changing anything"),
                    ButtonStyle::Secondary,
                    true,
                ),
                text(
                    match self.old() {
                        Some(old) => format!(
                            "{} {}",
                            self.tr("Modifier et recréer", "Edit and recreate"),
                            old.name
                        ),
                        None => self.tr("Nouveau conteneur", "New container").to_owned(),
                    },
                    TextStyle::Title,
                ),
            ],
            end: Vec::new(),
        }];
        if let Some(base) = &self.base {
            out.push(muted(self.tr(
                "Le nouveau conteneur est préparé avant l'arrêt de l'ancien. S'il ne démarre pas, l'ancien est remis en place. Ce qui était écrit hors des volumes est perdu.",
                "The new container is prepared before the old one stops. If it does not start, the old one is put back. Anything written outside volumes is lost.",
            )));
            if !base.old.project.is_empty() {
                out.push(View::Notice {
                    tone: Tone::Warning,
                    children: vec![text(
                        if self.english {
                            format!(
                                "Part of the compose project \u{201c}{}\u{201d}: the next \u{201c}up\u{201d} will put back what the compose file says.",
                                base.old.project
                            )
                        } else {
                            format!(
                                "Fait partie du projet compose « {} » : le prochain « up » remettra ce que dit le fichier compose.",
                                base.old.project
                            )
                        },
                        TextStyle::Body,
                    )],
                });
            }
        }
        out.push(row(vec![
            field(self.tr("Nom", "Name"), self.name.view(id("name"), "web")),
            field("Image", self.image.view(id("image"), "nginx:1.27")),
        ]));
        out.push(field(
            self.tr("Commande", "Command"),
            self.command.view(
                id("command"),
                self.tr("celle de l'image", "the one of the image"),
            ),
        ));

        out.push(self.list_view(List::Ports));
        out.push(self.list_view(List::Mounts));
        out.push(self.list_view(List::Env));

        let mut choices = vec![field(
            self.tr("Redémarrage", "Restart policy"),
            View::Select {
                id: id("restart"),
                options: RESTARTS.map(str::to_owned).to_vec(),
                selected: Some(self.restart.clone()),
            },
        )];
        if self.base.is_none() {
            let mut options = self.networks.clone();
            if options.is_empty() {
                options.push(self.network.clone());
            }
            choices.push(field(
                self.tr("Réseau", "Network"),
                View::Select {
                    id: id("network"),
                    options,
                    selected: Some(self.network.clone()),
                },
            ));
        }
        choices.push(field(
            self.tr("Mémoire au plus (512m, 1.5g)", "Memory limit (512m, 1.5g)"),
            self.memory
                .view(id("memory"), self.tr("sans limite", "no limit")),
        ));
        choices.push(field(
            self.tr("Cœurs au plus (0.5, 2)", "CPU limit (0.5, 2)"),
            self.cpus
                .view(id("cpus"), self.tr("sans limite", "no limit")),
        ));
        out.push(row(choices));

        if !self.errors.is_empty() {
            out.push(View::Notice {
                tone: Tone::Error,
                children: self
                    .errors
                    .iter()
                    .map(|e| text(e.clone(), TextStyle::Body))
                    .collect(),
            });
        }
        out.push(row(vec![
            action(
                "form-ok",
                Icon::Check,
                match self.base {
                    Some(_) => self.tr("Recréer le conteneur", "Recreate the container"),
                    None => self.tr("Créer et démarrer", "Create and start"),
                },
                ButtonStyle::Primary,
                false,
            ),
            action(
                "form-cancel",
                Icon::Close,
                self.tr("Annuler", "Cancel"),
                ButtonStyle::Secondary,
                false,
            ),
        ]));
        card(out)
    }

    fn list_view(&self, list: List) -> View {
        let (lines, word, icon, title, add, hint) = match list {
            List::Ports => (
                &self.ports,
                "port",
                Icon::Network,
                self.tr("Ports publiés", "Published ports"),
                self.tr("Ajouter un port", "Add a port"),
                "8080:80",
            ),
            List::Mounts => (
                &self.mounts,
                "mount",
                Icon::Disk,
                self.tr("Volumes et dossiers", "Volumes and folders"),
                self.tr("Ajouter un montage", "Add a mount"),
                "volume:/data",
            ),
            List::Env => (
                &self.env,
                "env",
                Icon::Key,
                "Variables",
                self.tr("Ajouter une variable", "Add a variable"),
                "",
            ),
        };
        let mut out = vec![View::Bar {
            start: vec![
                View::Icon {
                    icon,
                    tone: Tone::Neutral,
                },
                text(title, TextStyle::Strong),
                action(
                    format!("form:add:{word}"),
                    Icon::Plus,
                    add,
                    ButtonStyle::Ghost,
                    true,
                ),
            ],
            end: Vec::new(),
        }];
        if list == List::Mounts
            && let Some(kept) = self
                .base
                .as_ref()
                .and_then(|b| b.host["Mounts"].as_array())
                .filter(|m| !m.is_empty())
        {
            out.push(caption(format!(
                "{} {}",
                kept.len(),
                self.tr(
                    "autre(s) montage(s) gardé(s) tels quels (visibles dans la fiche).",
                    "other mount(s) kept as they are (shown in the card)."
                )
            )));
        }
        for line in lines {
            let key = line.key;
            let mut cells = Vec::new();
            if list == List::Env {
                cells.push(line.name.view(format!("form:env:name:{key}"), "NOM"));
                cells.push(line.value.view(
                    format!("form:env:value:{key}"),
                    if line.kept.is_some() {
                        self.tr("•••••••• (inchangée)", "•••••••• (unchanged)")
                    } else {
                        self.tr("valeur", "value")
                    },
                ));
                if line.kept.is_some() {
                    cells.push(action(
                        format!("form:see:env:{key}"),
                        Icon::Key,
                        self.tr("Afficher la valeur", "Show the value"),
                        ButtonStyle::Secondary,
                        true,
                    ));
                }
            } else {
                cells.push(line.name.view(format!("form:{word}:name:{key}"), hint));
            }
            cells.push(action(
                format!("form:del:{word}:{key}"),
                Icon::Trash,
                self.tr("Retirer", "Remove"),
                ButtonStyle::Danger,
                true,
            ));
            out.push(row(cells));
        }
        View::Column { children: out }
    }
}

fn remove(object: &mut Value, key: &str) {
    if let Some(map) = object.as_object_mut() {
        map.remove(key);
    }
}

fn strings(list: &Value) -> impl Iterator<Item = &str> {
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

/// Retire de `config` ce que l'image donnait déjà.
fn without_image_defaults(config: &mut Value, image: &Value) {
    if !image.is_object() {
        return;
    }
    let same = |config: &Value, key: &str| config[key] == image[key];
    // La commande de l'image ne compte que si son point d'entrée est gardé.
    if same(config, "Entrypoint") {
        remove(config, "Entrypoint");
        if same(config, "Cmd") {
            remove(config, "Cmd");
        }
    }
    for key in ["WorkingDir", "User", "Healthcheck", "StopSignal", "Shell"] {
        if same(config, key) {
            remove(config, key);
        }
    }
    if let Some(env) = config["Env"].as_array_mut() {
        let given = image["Env"].as_array();
        env.retain(|v| !given.is_some_and(|g| g.contains(v)));
    }
    for key in ["Labels", "Volumes", "ExposedPorts"] {
        if let Some(map) = config[key].as_object_mut() {
            map.retain(|k, v| image[key].get(k) != Some(v));
        }
    }
}

/// Réseaux du conteneur : celui donné à la création, puis ceux à rejoindre.
type Networks = (Option<(String, Value)>, Vec<(String, Value)>);

fn networks_of(inspect: &Value, mode: &str, id: &str) -> Networks {
    if matches!(mode, "host" | "none") || mode.starts_with("container:") {
        return (None, Vec::new());
    }
    let first_name = if mode == "default" { "bridge" } else { mode };
    let (mut first, mut others) = (None, Vec::new());
    for (name, network) in inspect["NetworkSettings"]["Networks"]
        .as_object()
        .into_iter()
        .flatten()
    {
        let mut settings = Map::new();
        for key in ["IPAMConfig", "Links", "DriverOpts"] {
            if !network[key].is_null() {
                settings.insert(key.into(), network[key].clone());
            }
        }
        // L'ancien identifiant court est ajouté par Docker lui-même.
        let aliases: Vec<&str> = strings(&network["Aliases"])
            .filter(|a| *a != short(id))
            .collect();
        if !aliases.is_empty() {
            settings.insert("Aliases".into(), json!(aliases));
        }
        let network_id = network["NetworkID"].as_str().unwrap_or_default();
        if name == first_name || network_id == mode {
            // Le réseau `bridge` n'accepte aucun réglage.
            first = (name != "bridge").then(|| (name.clone(), Value::Object(settings)));
        } else if is_safe_name(network_id) {
            others.push((network_id.to_owned(), Value::Object(settings)));
        }
    }
    (first, others)
}

/// Montages écrits comme `docker run -v`, plus les volumes anonymes créés par l'image : sans
/// eux, le nouveau conteneur repartirait avec des volumes vides.
fn binds_of(inspect: &Value) -> Vec<String> {
    let host = &inspect["HostConfig"];
    let mut binds: Vec<String> = strings(&host["Binds"]).map(str::to_owned).collect();
    let mut known: Vec<String> = binds
        .iter()
        .filter_map(|b| b.split(':').nth(1))
        .map(str::to_owned)
        .collect();
    known.extend(
        host["Mounts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| m["Target"].as_str())
            .map(str::to_owned),
    );
    for mount in inspect["Mounts"].as_array().into_iter().flatten() {
        if let (Some("volume"), Some(name), Some(target)) = (
            mount["Type"].as_str(),
            mount["Name"].as_str(),
            mount["Destination"].as_str(),
        ) && !known.iter().any(|k| k == target)
        {
            binds.push(format!("{name}:{target}"));
        }
    }
    binds
}

fn port_lines(bindings: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for (container, hosts) in bindings.as_object().into_iter().flatten() {
        let container = container.strip_suffix("/tcp").unwrap_or(container);
        for binding in hosts.as_array().into_iter().flatten() {
            let ip = binding["HostIp"].as_str().unwrap_or_default();
            let port = binding["HostPort"].as_str().unwrap_or_default();
            out.push(match (ip, port) {
                ("", "") => container.to_owned(),
                ("", port) => format!("{port}:{container}"),
                (ip, port) if ip.contains(':') => format!("[{ip}]:{port}:{container}"),
                (ip, port) => format!("{ip}:{port}:{container}"),
            });
        }
    }
    out
}

#[derive(Debug, PartialEq, Eq)]
struct Port {
    ip: String,
    host: String,
    /// « 80/tcp ».
    container: String,
}

/// `[ip:][port du serveur:]port du conteneur[/protocole]`.
fn parse_port(line: &str) -> Option<Port> {
    let (rest, protocol) = line.split_once('/').unwrap_or((line, "tcp"));
    if !matches!(protocol, "tcp" | "udp" | "sctp") {
        return None;
    }
    let number = |text: &str| text.parse::<u16>().is_ok_and(|n| n > 0);
    let mut parts = rest.rsplitn(3, ':');
    let container = parts.next()?;
    let host = parts.next().unwrap_or_default();
    let ip = parts.next().unwrap_or_default();
    let ip = ip
        .strip_prefix('[')
        .and_then(|i| i.strip_suffix(']'))
        .unwrap_or(ip);
    if !number(container)
        || (!host.is_empty() && !number(host))
        || (!ip.is_empty() && ip.parse::<std::net::IpAddr>().is_err())
    {
        return None;
    }
    Some(Port {
        ip: ip.to_owned(),
        host: host.to_owned(),
        container: format!("{container}/{protocol}"),
    })
}

/// `source:/destination[:options]`, source = chemin absolu ou nom de volume.
fn is_bind(bind: &str) -> bool {
    let parts: Vec<&str> = bind.split(':').collect();
    (2..=3).contains(&parts.len())
        && (parts[0].starts_with('/') || is_container_ref(parts[0]))
        && parts[1].starts_with('/')
        && !bind.chars().any(char::is_control)
}

/// Nom d'image : dépôt, étiquette ou empreinte. Il entre dans une adresse (téléchargement).
pub fn is_image_ref(image: &str) -> bool {
    image.len() <= 255
        && image
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && !image.contains("..")
        && !image.contains("//")
        && !image.ends_with(['/', ':', '@'])
        && image
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | ':' | '@'))
}

/// Image avec son étiquette : sans elle, Docker téléchargerait TOUTES les étiquettes.
pub fn with_tag(image: &str) -> String {
    let last = image.rsplit('/').next().unwrap_or(image);
    if last.contains([':', '@']) {
        image.to_owned()
    } else {
        format!("{image}:latest")
    }
}

/// Commande sur une ligne, avec des guillemets où il en faut.
pub fn join_command(words: &Value) -> String {
    strings(words)
        .map(|word| {
            let plain = !word.is_empty()
                && word
                    .chars()
                    .all(|c| !c.is_whitespace() && !matches!(c, '\'' | '"' | '\\'));
            if plain {
                word.to_owned()
            } else {
                format!("'{}'", word.replace('\'', r"'\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Mots d'une commande, avec les règles de guillemets d'un shell (aucun shell n'est lancé).
fn split_command(line: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some('\''), '\'') | (Some('"'), '"') => quote = None,
            (Some('\''), c) => word.get_or_insert_default().push(c),
            (_, '\\') => word.get_or_insert_default().push(chars.next()?),
            (Some(_), c) => word.get_or_insert_default().push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            (None, c) if c.is_whitespace() => words.extend(word.take()),
            (None, c) => word.get_or_insert_default().push(c),
        }
    }
    words.extend(word);
    quote.is_none().then_some(words)
}

/// Octets écrits comme `docker run -m` : `512m`, `1.5g`.
fn parse_memory(text: &str) -> Option<i64> {
    let text = text.to_lowercase().replace(',', ".").replace(' ', "");
    let text = text.trim_end_matches('b');
    let (number, unit) = match text.char_indices().last()? {
        (i, 'k') => (&text[..i], 1u64 << 10),
        (i, 'm') => (&text[..i], 1 << 20),
        (i, 'g') => (&text[..i], 1 << 30),
        (i, 't') => (&text[..i], 1 << 40),
        _ => (text, 1),
    };
    let value = number.parse::<f64>().ok()? * unit as f64;
    (value.is_finite() && (0.0..1e17).contains(&value)).then_some(value.round() as i64)
}

pub fn memory_text(bytes: i64) -> String {
    if bytes <= 0 {
        return String::new();
    }
    for (unit, letter) in [(1i64 << 30, "g"), (1 << 20, "m"), (1 << 10, "k")] {
        if bytes % unit == 0 {
            return format!("{}{letter}", bytes / unit);
        }
    }
    bytes.to_string()
}

/// Limite de processeur en cœurs, vide sans limite.
pub fn cpus_text(host: &Value) -> String {
    let nano = host["NanoCpus"].as_i64().unwrap_or(0);
    let quota = host["CpuQuota"].as_i64().unwrap_or(0);
    let period = Some(host["CpuPeriod"].as_i64().unwrap_or(0))
        .filter(|p| *p > 0)
        .unwrap_or(100_000);
    let cores = if nano > 0 {
        nano as f64 / 1e9
    } else if quota > 0 {
        quota as f64 / period as f64
    } else {
        return String::new();
    };
    let text = format!("{cores:.3}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// Limites changées par rapport à `host` (0 = plus de limite, `None` = pas touché).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Limits {
    pub memory: Option<i64>,
    pub swap: i64,
    pub nano_cpus: Option<i64>,
}

pub fn limits(
    memory: &str,
    cpus: &str,
    host: &Value,
    english: bool,
) -> Result<Limits, Vec<String>> {
    let mut out = Limits::default();
    let mut errors = Vec::new();
    let old = host["Memory"].as_i64().unwrap_or(0);
    let wanted = if memory.is_empty() {
        Some(0)
    } else {
        parse_memory(memory).filter(|m| *m == 0 || *m >= MIN_MEMORY)
    };
    match wanted {
        None => errors.push(
            if english {
                "Memory: a size such as 512m or 1.5g, 6m at least."
            } else {
                "Mémoire : une taille comme 512m ou 1.5g, 6m au moins."
            }
            .to_owned(),
        ),
        Some(wanted) if wanted != old => {
            out.memory = Some(wanted);
            // Le swap garde la même règle qu'avant : illimité, interdit, ou le double (défaut).
            out.swap = match host["MemorySwap"].as_i64().unwrap_or(0) {
                _ if wanted == 0 => 0,
                -1 => -1,
                swap if old > 0 && swap == old => wanted,
                _ => wanted.saturating_mul(2),
            };
        }
        Some(_) => {}
    }
    if cpus != cpus_text(host) {
        let wanted = if cpus.is_empty() {
            Some(0.0)
        } else {
            cpus.replace(',', ".")
                .parse::<f64>()
                .ok()
                .filter(|c| (0.01..=1024.0).contains(c))
        };
        match wanted {
            Some(cores) => out.nano_cpus = Some((cores * 1e9).round() as i64),
            None => errors.push(
                if english {
                    "CPU: a number of cores such as 0.5 or 2."
                } else {
                    "Processeur : un nombre de cœurs comme 0.5 ou 2."
                }
                .to_owned(),
            ),
        }
    }
    if errors.is_empty() {
        Ok(out)
    } else {
        Err(errors)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Conteneur compose avec un volume anonyme, deux réseaux et des valeurs de l'image.
    pub fn inspect() -> Value {
        json!({
            "Id": "aaaaaaaaaaaa1111", "Name": "/web", "Image": "sha256:0123",
            "State": {"Running": true},
            "Config": {
                "Hostname": "aaaaaaaaaaaa", "Image": "nginx:1.27",
                "Env": ["PATH=/usr/bin", "TOKEN=s3cret = x", "GONE"],
                "Cmd": ["nginx", "-g", "daemon off;"], "Entrypoint": ["/entry.sh"],
                "Labels": {"maintainer": "nginx", "com.docker.compose.project": "shop"},
                "ExposedPorts": {"80/tcp": {}}, "Volumes": {"/cache": {}},
            },
            "HostConfig": {
                "Binds": ["/srv/site:/usr/share/nginx/html:ro"], "NetworkMode": "shop_default",
                "PortBindings": {"80/tcp": [{"HostIp": "", "HostPort": "8080"}],
                                 "53/udp": [{"HostIp": "127.0.0.1", "HostPort": "53"}]},
                "RestartPolicy": {"Name": "on-failure", "MaximumRetryCount": 3},
                "Memory": 536870912, "MemorySwap": -1, "NanoCpus": 0,
                "CpuQuota": 150000, "CpuPeriod": 100000,
                "Links": ["/db:/web/base"], "Privileged": false, "CapAdd": ["NET_ADMIN"],
            },
            "Mounts": [
                {"Type": "bind", "Source": "/srv/site", "Destination": "/usr/share/nginx/html"},
                {"Type": "volume", "Name": "f00d", "Destination": "/cache"},
            ],
            "NetworkSettings": {"Networks": {
                "shop_default": {"NetworkID": "net1", "Aliases": ["web", "aaaaaaaaaaaa"],
                                 "IPAMConfig": {"IPv4Address": "10.1.0.9"}, "IPAddress": "10.1.0.9"},
                "proxy": {"NetworkID": "net2", "Aliases": null},
            }},
        })
    }

    pub fn image() -> Value {
        json!({"Config": {
            "Env": ["PATH=/usr/bin"], "Cmd": ["nginx", "-g", "daemon off;"],
            "Entrypoint": ["/entry.sh"], "Labels": {"maintainer": "nginx"},
            "ExposedPorts": {"80/tcp": {}}, "Volumes": {"/cache": {}},
        }})
    }

    #[test]
    fn recreating_keeps_everything_but_the_defaults_of_the_image() {
        let form = Form::recreate(false, &inspect(), &image()).unwrap();
        let plan = form.plan().unwrap();
        let body = &plan.body;
        assert_eq!(plan.name, "web");
        assert!(plan.old.as_ref().is_some_and(|o| o.running));
        // Venu de l'image ou de l'ancien identifiant : laissé à la nouvelle image.
        for key in ["Hostname", "Cmd", "Entrypoint"] {
            assert!(body[key].is_null(), "{key}");
        }
        assert_eq!(body["Env"], json!(["GONE", "TOKEN=s3cret = x"]));
        assert_eq!(
            body["Labels"],
            json!({"com.docker.compose.project": "shop"})
        );
        let host = &body["HostConfig"];
        // Le volume anonyme est repris par son nom : ses données suivent.
        assert_eq!(
            host["Binds"],
            json!(["/srv/site:/usr/share/nginx/html:ro", "f00d:/cache"])
        );
        assert_eq!(
            host["PortBindings"],
            inspect()["HostConfig"]["PortBindings"]
        );
        for key in [
            "RestartPolicy",
            "Memory",
            "MemorySwap",
            "CpuQuota",
            "CapAdd",
        ] {
            assert_eq!(host[key], inspect()["HostConfig"][key], "{key}");
        }
        assert_eq!(host["Links"], json!(["db:base"]));
        assert_eq!(
            body["NetworkingConfig"]["EndpointsConfig"],
            json!({"shop_default": {"IPAMConfig": {"IPv4Address": "10.1.0.9"}, "Aliases": ["web"]}})
        );
        assert_eq!(plan.others, vec![("net2".to_owned(), json!({}))]);

        // Image supprimée du serveur : tout est repris tel quel.
        let blind = Form::recreate(false, &inspect(), &Value::Null).unwrap();
        assert_eq!(blind.plan().unwrap().body["Entrypoint"][0], "/entry.sh");
        // `--rm` : pas de retour en arrière possible.
        let mut volatile = inspect();
        volatile["HostConfig"]["AutoRemove"] = json!(true);
        assert!(Form::recreate(false, &volatile, &image()).is_err());
        // Trop de variables pour le formulaire : refusé, aucune n'est perdue en silence.
        let mut many = inspect();
        let env: Vec<String> = (0..=MAX_LINES).map(|i| format!("V{i}=x")).collect();
        many["Config"]["Env"] = json!(env);
        assert!(Form::recreate(false, &many, &image()).is_err());
        many["Config"]["Env"] = json!(env[1..]);
        let full = Form::recreate(false, &many, &image()).unwrap();
        assert_eq!(full.plan().unwrap().body["Env"], json!(env[1..]));
    }

    #[test]
    fn changes_go_into_the_request_and_secrets_stay_masked() {
        let mut form = Form::recreate(false, &inspect(), &image()).unwrap();
        let page = |form: &Form| serde_json::to_string(&form.view()).unwrap();
        assert!(!page(&form).contains("s3cret") && page(&form).contains("inchangée"));
        let key = form.env[0].key;
        form.input("image", "nginx:1.28");
        form.input("command", r#"sh -c "echo 'a b'""#);
        form.input("memory", "1g");
        form.input("cpus", "");
        form.select("restart", "always");
        form.input(&format!("env:value:{key}"), "nouveau");
        form.click("add:env");
        form.input(&format!("env:name:{}", form.last_key), "VIDE");
        let body = form.plan().unwrap().body;
        assert_eq!(body["Image"], "nginx:1.28");
        assert_eq!(body["Cmd"], json!(["sh", "-c", "echo 'a b'"]));
        assert_eq!(body["Env"], json!(["GONE", "TOKEN=nouveau", "VIDE="]));
        let host = &body["HostConfig"];
        assert_eq!(host["Memory"], 1 << 30);
        assert_eq!(host["MemorySwap"], -1, "swap illimité gardé");
        assert_eq!(
            (&host["NanoCpus"], &host["CpuQuota"]),
            (&json!(0), &json!(0))
        );
        assert_eq!(host["RestartPolicy"], json!({"Name": "always"}));

        let mut form = Form::recreate(false, &inspect(), &image()).unwrap();
        form.click(&format!("see:env:{key}"));
        assert!(page(&form).contains("s3cret"));
        // Retirer une ligne ne touche pas aux autres.
        form.click(&format!("del:env:{key}"));
        assert_eq!(form.plan().unwrap().body["Env"], json!(["GONE"]));
    }

    #[test]
    fn a_new_container_is_checked_field_by_field() {
        let mut form = Form::new(false);
        form.networks = vec!["bridge".into(), "app".into()];
        form.click("add:port");
        form.input("port:name:1", "99999:80");
        form.click("add:mount");
        form.input("mount:name:2", "relatif/../x:/data");
        form.input("memory", "3m");
        form.input("command", "sh -c 'x");
        let errors = form.plan().unwrap_err();
        assert_eq!(errors.len(), 6, "{errors:?}");

        form.input("name", "site");
        form.input("image", "nginx");
        form.input("command", "");
        form.input("port:name:1", "8080:80");
        form.input("mount:name:2", "data:/data:ro");
        form.input("memory", "");
        form.select("network", "app");
        form.select("network", "inconnu");
        let plan = form.plan().unwrap();
        assert_eq!(
            plan.body,
            json!({
                "Image": "nginx", "Env": [], "ExposedPorts": {"80/tcp": {}},
                "HostConfig": {
                    "PortBindings": {"80/tcp": [{"HostIp": "", "HostPort": "8080"}]},
                    "Binds": ["data:/data:ro"], "NetworkMode": "app",
                    "RestartPolicy": {"Name": "unless-stopped"},
                },
            })
        );
    }

    #[test]
    fn small_texts_are_read_both_ways() {
        for (text, bytes) in [
            ("512m", 536_870_912),
            ("1.5g", 1_610_612_736),
            ("1,5 Gb", 1_610_612_736),
            ("8192k", 8 << 20),
            ("7000000", 7_000_000),
        ] {
            assert_eq!(parse_memory(text), Some(bytes), "{text}");
        }
        for bad in ["", "m", "-1g", "12x", "nan", "inf"] {
            assert_eq!(parse_memory(bad), None, "{bad}");
        }
        assert_eq!(memory_text(1_610_612_736), "1536m");
        assert_eq!(cpus_text(&json!({"NanoCpus": 1_500_000_000u64})), "1.5");
        assert_eq!(cpus_text(&json!({"CpuQuota": 200_000})), "2");
        for port in ["80", "8080:80", "127.0.0.1:53:53/udp", "[::1]:80:80"] {
            assert!(parse_port(port).is_some(), "{port}");
        }
        for port in ["", "0:80", "80/icmp", "x:80", "1.2.3:80:80", "80-90:80"] {
            assert!(parse_port(port).is_none(), "{port}");
        }
        let words = json!(["sh", "-c", "it's", ""]);
        assert_eq!(
            split_command(&join_command(&words)).unwrap(),
            ["sh", "-c", "it's", ""]
        );
        for good in ["nginx", "ghcr.io/a/b:1", "localhost:5000/x", "a@sha256:00"] {
            assert!(is_image_ref(good), "{good}");
        }
        for bad in ["", "a b", "../x", "a//b", "a?x=1", "a:", "é"] {
            assert!(!is_image_ref(bad), "{bad}");
        }
        assert_eq!(with_tag("localhost:5000/x"), "localhost:5000/x:latest");
        assert_eq!(with_tag("nginx:1.27"), "nginx:1.27");
    }
}
