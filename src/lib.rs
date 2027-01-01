//! Plugin Docker de Roselet (étapes 28b et 28c) : conteneurs, images, volumes, réseaux et
//! projets compose des hôtes où l'utilisateur a permis Docker, shell dans un conteneur.
//!
//! Le plugin ne voit ni adresse ni secret : il envoie des requêtes de l'API Docker Engine
//! (méthode, chemin, corps) que Roselet vérifie puis fait passer par SA connexion SSH. Tout ce
//! qui vient du serveur (noms, identifiants) est revérifié avant d'entrer dans un chemin.

mod browse;
mod containers;
mod deploy;
mod detail;
mod form;
mod history;
mod hooks;
mod images;
mod lint;
mod nav;
mod networks;
mod overview;
mod pull;
mod resources;
mod stacks;
mod volumes;

use std::collections::BTreeMap;

use roselet_plugin_sdk::Plugin;
use roselet_plugin_sdk::api::{
    ButtonStyle, ComposeAction, Event, Icon, Permission, Request, Response, TabItem, TextStyle,
    Tone, UiEvent, View,
};
use roselet_plugin_sdk::view::{column, muted, row, text};
use serde_json::Value;

use deploy::Deploy;
use detail::Detail;
use form::Form;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Tab {
    #[default]
    Overview,
    Containers,
    Images,
    Volumes,
    Networks,
    Compose,
}

impl Tab {
    const ALL: [Tab; 6] = [
        Self::Overview,
        Self::Containers,
        Self::Images,
        Self::Volumes,
        Self::Networks,
        Self::Compose,
    ];

    fn id(self) -> &'static str {
        match self {
            Self::Overview => "tab-overview",
            Self::Containers => "tab-containers",
            Self::Images => "tab-images",
            Self::Volumes => "tab-volumes",
            Self::Networks => "tab-networks",
            Self::Compose => "tab-compose",
        }
    }
}

/// Conteneur tel que listé par `GET /containers/json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Container {
    pub id: String,
    pub name: String,
    pub image: String,
    pub state: String,
    pub status: String,
    pub ports: String,
    /// Projet compose (étiquette `com.docker.compose.project`), vide sans projet.
    pub project: String,
    /// Création (secondes depuis 1970), 0 si inconnue.
    pub created: i64,
    /// Image avec laquelle il a été créé (`sha256:…`).
    pub image_id: String,
    /// Volumes montés, puis réseaux avec son adresse.
    pub volumes: Vec<String>,
    pub networks: Vec<(String, String)>,
    /// Fichiers compose de son dernier déploiement (étiquette posée par compose).
    pub config_files: String,
    /// Conteneur temporaire de « Parcourir ».
    pub helper: bool,
}

/// Projet listé par `docker compose ls --all --format json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    pub name: String,
    pub status: String,
    /// Fichiers compose (chemins absolus seulement).
    pub files: Vec<String>,
    /// Ce que Docker en dit, tel quel.
    pub listed: String,
}

#[derive(Debug, Default)]
pub struct DockerPlugin {
    english: bool,
    granted: Vec<Permission>,
    /// Hôtes où Docker est permis (ordre de Roselet) et leurs noms quand on les connaît.
    hosts: Vec<u64>,
    names: BTreeMap<u64, String>,
    host: Option<u64>,
    tab: Tab,
    version: Option<String>,
    containers: Vec<Container>,
    /// Recherche, filtres, cases, relevés et actions de la liste des conteneurs.
    list: containers::List,
    images: Vec<images::Image>,
    volumes: Vec<volumes::Volume>,
    networks: Vec<networks::Network>,
    /// Recherche, panneau et confirmation de l'onglet Images, Volumes ou Réseaux.
    res: resources::Resources,
    tasks: resources::Tasks,
    /// Tailles calculées par Docker, quand elles sont arrivées.
    volume_sizes: BTreeMap<String, u64>,
    build_cache: Option<u64>,
    image_card: images::ImageCard,
    updates: images::Updates,
    pulls: pull::Pulls,
    /// Volume parcouru, et conteneurs temporaires à supprimer dès que leur nom est connu.
    browse: Option<browse::Browse>,
    browse_orphans: BTreeMap<String, u64>,
    /// Chiffres clés, place disque et activité.
    overview: overview::Overview,
    projects: Vec<Project>,
    /// Stack ouverte (fichiers, vérification, déploiement).
    stacks: stacks::Stacks,
    /// Récepteur de webhooks et stacks reliées à un dépôt.
    hooks: hooks::Hooks,
    detail: Option<Detail>,
    /// « Nouveau conteneur » ou « Modifier et recréer » ouvert.
    form: Option<Form>,
    /// État du conteneur à recréer, en attendant son image.
    pending_inspect: Value,
    /// Création ou remplacement en cours, ou son échec encore affiché.
    deploy: Option<Deploy>,
    /// Pages visitées, la dernière à la fin.
    trail: Vec<nav::Page>,
    /// Pages quittées par un retour, pour « suivant ».
    ahead: Vec<nav::Page>,
    /// Requête en cours par usage : une réponse plus ancienne est ignorée.
    waiting: BTreeMap<&'static str, String>,
    seq: u64,
    error: Option<String>,
    /// La prochaine lecture de la liste n'efface pas l'erreur affichée.
    keep_error: bool,
    notice: Option<String>,
}

impl DockerPlugin {
    fn tr<'a>(&self, fr: &'a str, en: &'a str) -> &'a str {
        if self.english { en } else { fr }
    }

    fn can(&self, permission: Permission) -> bool {
        self.granted.contains(&permission)
    }

    fn host_name(&self, id: u64) -> String {
        self.names
            .get(&id)
            .cloned()
            .unwrap_or_else(|| format!("#{id}"))
    }

    /// Nouvelle requête : son identifiant remplace la précédente du même usage.
    fn call(&mut self, purpose: &'static str, method: &str, path: String) -> Option<Request> {
        self.call_with(purpose, method, path, None)
    }

    fn call_with(
        &mut self,
        purpose: &'static str,
        method: &str,
        path: String,
        body: Option<String>,
    ) -> Option<Request> {
        let host = self.host?;
        self.seq += 1;
        let id = format!("{purpose}-{}", self.seq);
        self.waiting.insert(purpose, id.clone());
        Some(Request::Docker {
            id,
            host,
            method: method.into(),
            path,
            body,
        })
    }

    /// Liste des stacks (`docker compose ls`).
    fn list_projects(&mut self) -> Option<Request> {
        let host = self.host?;
        self.seq += 1;
        let id = format!("list-{}", self.seq);
        self.waiting.insert("list", id.clone());
        Some(Request::DockerCompose {
            id,
            host,
            action: ComposeAction::Ls,
            project: None,
            files: Vec::new(),
            options: Vec::new(),
            live: false,
            draft: None,
        })
    }

    /// Réponse de `docker compose ls`.
    fn projects_listed(&mut self, id: &str, status: Option<u32>, stdout: &str, stderr: &str) {
        if self.purpose_of(id) != Some("list") {
            return;
        }
        if status != Some(0) {
            self.error = Some(format!(
                "docker compose ls : {} {} — {}",
                self.tr("code", "exit code"),
                status.map_or_else(|| "?".to_owned(), |s| s.to_string()),
                stderr.trim().chars().take(300).collect::<String>()
            ));
            return;
        }
        let json: Value = serde_json::from_str(stdout).unwrap_or(Value::Null);
        self.projects_read(projects(&json));
    }

    /// Usage d'une réponse, seulement si c'est la dernière demandée pour cet usage.
    fn purpose_of(&mut self, id: &str) -> Option<&'static str> {
        let purpose = self
            .waiting
            .iter()
            .find(|(_, waited)| waited.as_str() == id)
            .map(|(purpose, _)| *purpose)?;
        self.waiting.remove(purpose);
        Some(purpose)
    }

    fn refresh(&mut self) -> Vec<Request> {
        let path = match self.tab {
            Tab::Overview => {
                let mut requests = self.refresh_overview();
                if self.version.is_none() {
                    requests.extend(self.call("version", "GET", "/version".into()));
                }
                return requests;
            }
            Tab::Containers => "/containers/json?all=1".into(),
            Tab::Images | Tab::Volumes | Tab::Networks => {
                let mut requests = self.refresh_resources();
                if self.version.is_none() {
                    requests.extend(self.call("version", "GET", "/version".into()));
                }
                return requests;
            }
            Tab::Compose => {
                let mut requests: Vec<Request> = self.list_projects().into_iter().collect();
                requests.extend(self.refresh_stack());
                requests.extend(self.refresh_hooks());
                if self.version.is_none() {
                    requests.extend(self.call("version", "GET", "/version".into()));
                }
                return requests;
            }
        };
        let mut requests: Vec<Request> = self.call("list", "GET", path).into_iter().collect();
        if self.version.is_none() {
            requests.extend(self.call("version", "GET", "/version".into()));
        }
        requests
    }

    /// Choix d'un hôte : tout ce qui concernait le précédent est oublié.
    fn choose_host(&mut self, host: Option<u64>) -> Vec<Request> {
        let mut requests = self.stop_following();
        requests.extend(self.close_browse());
        self.host = host;
        self.version = None;
        self.containers.clear();
        self.list.reset();
        self.images.clear();
        self.volumes.clear();
        self.networks.clear();
        self.res = resources::Resources::default();
        self.tasks = resources::Tasks::default();
        self.volume_sizes.clear();
        self.build_cache = None;
        self.updates = images::Updates::default();
        self.overview = overview::Overview::default();
        self.projects.clear();
        self.stacks = stacks::Stacks::default();
        self.hooks = hooks::Hooks::default();
        self.trail.clear();
        self.ahead.clear();
        self.detail = None;
        self.form = None;
        self.waiting.clear();
        self.error = None;
        self.notice = None;
        if let Some(host) = host {
            if self.can(Permission::Storage) {
                requests.push(Request::StorageSet {
                    key: "host".into(),
                    value: Some(host.to_string()),
                });
            }
            requests.extend(self.refresh());
        }
        requests
    }

    /// Événements du formulaire ; `false` = pas pour lui.
    fn form_ui(&mut self, event: &UiEvent) -> bool {
        let Some(form) = &mut self.form else {
            return false;
        };
        match event {
            UiEvent::Input { id, value } => match id.strip_prefix("form:") {
                Some(field) => form.input(field, value),
                None => return false,
            },
            UiEvent::Select { id, value } => match id.strip_prefix("form:") {
                Some(field) => form.select(field, value),
                None => return false,
            },
            UiEvent::Click { id } => match id.strip_prefix("form:") {
                Some(button) => form.click(button),
                None => return false,
            },
            // Entrée fait réafficher la valeur du plugin : elle doit être à jour.
            UiEvent::Submit { id } if id.starts_with("form:") => form.park(),
            _ => return false,
        }
        true
    }

    fn open_tab(&mut self, tab: Tab) -> Vec<Request> {
        let mut requests = self.stop_following();
        requests.extend(self.close_browse());
        self.res = resources::Resources::default();
        self.list.hide();
        if let Some(form) = &mut self.form {
            form.park();
        }
        self.hooks.park();
        self.tab = tab;
        self.detail = None;
        self.notice = None;
        self.error = None;
        requests.extend(self.refresh());
        requests
    }

    fn on_ui(&mut self, event: UiEvent) -> Vec<Request> {
        let (from, host, back) = (self.current_page(), self.host, nav::is_back(&event));
        let mut requests = self.on_gesture(event);
        // Les pages d'un autre hôte sont oubliées.
        if self.host == host {
            requests.extend(self.moved(from, back));
        }
        requests
    }

    fn on_gesture(&mut self, event: UiEvent) -> Vec<Request> {
        if self.tab == Tab::Containers {
            if self.form_ui(&event) {
                return Vec::new();
            }
            if let Some(requests) = self.detail_ui(&event) {
                return requests;
            }
        }
        if let Some(requests) = self.overview_ui(&event) {
            return requests;
        }
        if let Some(requests) = self.hooks_ui(&event) {
            return requests;
        }
        if let Some(requests) = self.stack_ui(&event) {
            return requests;
        }
        if let Some(requests) = self.resource_ui(&event) {
            return requests;
        }
        if let Some(requests) = self.list_ui(&event) {
            return requests;
        }
        match event {
            UiEvent::Select { id, value } if id == "tab" => {
                let Some(tab) = Tab::ALL.into_iter().find(|t| t.id() == value) else {
                    return Vec::new();
                };
                self.open_tab(tab)
            }
            UiEvent::Select { id, value } if id == "host" => {
                let host = self
                    .hosts
                    .iter()
                    .copied()
                    .find(|h| self.host_name(*h) == value);
                self.choose_host(host)
            }
            UiEvent::Click { id } => {
                self.notice = None;
                match id.as_str() {
                    "refresh" => {
                        self.error = None;
                        self.list.stop_round();
                        self.renew_overview();
                        let mut requests = self.refresh();
                        requests.extend(self.refresh_detail());
                        requests
                    }
                    "close" => {
                        let mut requests = self.stop_following();
                        self.detail = None;
                        requests.extend(self.refresh());
                        requests
                    }
                    "new" => self.new_form(),
                    "form-ok" => self.submit_form(),
                    "form-cancel" => {
                        self.form = None;
                        self.close_deploy();
                        self.refresh()
                    }
                    "deploy-pull" => self.pull_missing(),
                    "deploy-pull-cancel" => self.cancel_deploy_pull(),
                    "deploy-close" => {
                        self.close_deploy();
                        self.refresh()
                    }
                    "cancel-remove" => {
                        if let Some(detail) = &mut self.detail {
                            detail.confirm = None;
                        }
                        Vec::new()
                    }
                    action => self.container_action(action),
                }
            }
            UiEvent::Row { id, row } => {
                // Un identifiant venu du serveur n'entre dans un chemin que s'il est sûr.
                if !is_safe_name(&row) {
                    return Vec::new();
                }
                // Les tableaux de la fiche ne se choisissent pas.
                if id.starts_with("group:") {
                    self.open_container(row)
                } else {
                    Vec::new()
                }
            }
            _ => Vec::new(),
        }
    }

    fn on_reply(&mut self, id: String, status: u16, body: String) -> Vec<Request> {
        let Some(purpose) = self.purpose_of(&id) else {
            return Vec::new();
        };
        if !(200..300).contains(&status) && status != 304 {
            // L'heure du serveur ne sert qu'à l'affichage des dates.
            if purpose == "info" || self.overview_failed(purpose) || self.resource_failed(purpose) {
                return Vec::new();
            }
            if purpose == "form-image" {
                // Image supprimée depuis : le conteneur se recrée sans elle.
                self.open_form(&Value::Null);
                return Vec::new();
            }
            self.error = Some(format!("HTTP {status} : {}", daemon_message(&body)));
            self.notice = None;
            if let Some(detail) = &mut self.detail {
                detail.confirm = None;
            }
            return Vec::new();
        }
        let json: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        if let Some(requests) = self.detail_reply(purpose, &json) {
            return requests;
        }
        if let Some(requests) = self.resource_reply(purpose, &json) {
            return requests;
        }
        if let Some(requests) = self.hooks_read(purpose, &json) {
            return requests;
        }
        match purpose {
            "version" => {
                self.version = Some(format!(
                    "Docker {} · API {}",
                    json["Version"].as_str().unwrap_or("?"),
                    json["ApiVersion"].as_str().unwrap_or("?")
                ));
                Vec::new()
            }
            "list" => {
                if !std::mem::take(&mut self.keep_error) {
                    self.error = None;
                }
                match self.tab {
                    Tab::Overview | Tab::Containers => {
                        self.containers = containers(&json);
                        let mut changed = false;
                        if let Some(detail) = &mut self.detail
                            && let Some(found) = self.containers.iter().find(|c| c.id == detail.id)
                        {
                            changed = detail.known.as_ref().map(|k| &k.state) != Some(&found.state);
                            detail.known = Some(found.clone());
                        }
                        let mut requests = self.list_read();
                        requests.extend(self.ask_past());
                        requests.extend(self.note_deployments(None));
                        if changed {
                            requests.extend(self.refresh_detail());
                        }
                        return requests;
                    }
                    Tab::Images => self.images = images::images(&json),
                    Tab::Volumes => self.volumes = volumes::volumes(&json),
                    Tab::Networks => self.networks = networks::networks(&json),
                    Tab::Compose => {}
                }
                Vec::new()
            }
            "stack-services" => {
                let found = containers(&json);
                let noted = self.note_deployments(Some(&found));
                self.services_read(found);
                noted.into_iter().collect()
            }
            "info" => self.clock_read(&json).into_iter().collect(),
            "machine" => self.machine_read(&json),
            "disk" => {
                self.disk_read(&json);
                Vec::new()
            }
            "form-networks" => {
                if let Some(form) = &mut self.form {
                    form.networks = networks::networks(&json)
                        .into_iter()
                        .map(|n| n.name)
                        .filter(|name| !name.is_empty())
                        .collect();
                }
                Vec::new()
            }
            "action" => {
                self.error = None;
                self.notice = Some(self.tr("Fait.", "Done.").into());
                let mut requests = self.refresh();
                requests.extend(self.after_action());
                requests
            }
            "remove" => {
                self.error = None;
                let mut requests = self.stop_following();
                self.notice = Some(self.tr("Supprimé.", "Removed.").into());
                self.detail = None;
                requests.extend(self.refresh());
                requests
            }
            _ => Vec::new(),
        }
    }

    /// Réponse à une demande suivie par les onglets Images, Volumes ou Réseaux.
    fn tab_reply(&mut self, id: &str, reply: Result<(u16, &str), &str>) -> Option<Vec<Request>> {
        self.task_reply(id, reply)
            .or_else(|| self.update_reply(id, reply))
            .or_else(|| self.browse_reply(id, reply))
            .or_else(|| self.hooks_reply(id, reply))
    }

    fn on_end(&mut self, id: &str, error: Option<String>) {
        if self.logs_ended(id, error.as_deref()) {
            return;
        }
        // Demande simple qui a échoué (connexion, socket refusé…).
        if let Some(purpose) = self.purpose_of(id)
            && !self.overview_failed(purpose)
            && !self.resource_failed(purpose)
            && let Some(error) = error
        {
            self.error = Some(error);
        }
    }

    fn respond(&self, requests: Vec<Request>) -> Response {
        Response {
            view: Some(self.view()),
            requests,
            history: Some(self.history()),
            ..Default::default()
        }
    }

    fn view(&self) -> View {
        // Pas de titre : l’en-tête de Roselet porte déjà le nom du plugin.
        let mut page = Vec::new();
        if !self.can(Permission::Docker) || self.hosts.is_empty() {
            page.push(text(
                self.tr(
                    "Aucun hôte où Docker est permis. Dans la page Plugins, carte « Docker » : activez la permission Docker puis cochez les hôtes voulus.",
                    "No host where Docker is allowed. In the Plugins page, \u{201c}Docker\u{201d} card: turn the Docker permission on, then tick the hosts you want.",
                ),
                TextStyle::Warning,
            ));
            return column(page);
        }
        let names: Vec<String> = self.hosts.iter().map(|h| self.host_name(*h)).collect();
        let mut top = vec![
            muted(self.tr("Hôte", "Host")),
            View::Select {
                id: "host".into(),
                options: names,
                selected: self.host.map(|h| self.host_name(h)),
            },
        ];
        if let Some(version) = &self.version {
            top.push(View::Badge {
                text: version.clone(),
                tone: Tone::Success,
            });
        }
        if self.host.is_some() {
            top.push(View::Action {
                id: "refresh".into(),
                icon: Icon::Refresh,
                label: self.tr("Actualiser", "Refresh").into(),
                style: ButtonStyle::Secondary,
                compact: true,
                enabled: true,
            });
        }
        // À côté de l'hôte : le message ne décale pas la page quand il apparaît.
        if let Some(notice) = &self.notice {
            top.push(text(notice.clone(), TextStyle::Success));
        }
        page.push(row(top));
        let Some(_) = self.host else {
            page.push(muted(self.tr(
                "Choisissez un hôte : Roselet s'y connecte (clé d'hôte et mot de passe comme pour un terminal).",
                "Choose a host: Roselet connects to it (host key and password as for a terminal).",
            )));
            return column(page);
        };
        let tabs = Tab::ALL.into_iter().map(|tab| {
            let (label, icon) = match tab {
                Tab::Overview => (self.tr("Vue d'ensemble", "Overview"), Icon::Dashboard),
                Tab::Containers => (self.tr("Conteneurs", "Containers"), Icon::Container),
                Tab::Images => ("Images", Icon::Layers),
                Tab::Volumes => ("Volumes", Icon::Disk),
                Tab::Networks => (self.tr("Réseaux", "Networks"), Icon::Network),
                Tab::Compose => ("Stacks", Icon::Folder),
            };
            TabItem {
                id: tab.id().into(),
                label: label.into(),
                icon: Some(icon),
                count: None,
            }
        });
        page.push(View::Tabs {
            id: "tab".into(),
            items: tabs.collect(),
            selected: self.tab.id().into(),
        });
        if let Some(error) = &self.error {
            page.push(text(error.clone(), TextStyle::Error));
        }
        match self.tab {
            Tab::Overview => page.extend(self.overview_view()),
            Tab::Containers => page.extend(self.containers_view()),
            Tab::Compose => page.extend(self.stacks_view()),
            _ => page.extend(self.resources_view()),
        }
        column(page)
    }

    /// La fiche ou le formulaire remplace la liste (« Retour » pour revenir).
    fn containers_view(&self) -> Vec<View> {
        let mut out: Vec<View> = self
            .deploy
            .iter()
            .map(|deploy| self.deploy_view(deploy))
            .collect();
        let running = self.deploy.as_ref().is_some_and(Deploy::is_running);
        match (&self.form, &self.detail) {
            // Un échec s'affiche seul : au-dessus du formulaire, il serait hors de l'écran.
            (Some(_), _) if self.deploy.is_some() && !running => {}
            (Some(form), _) if self.deploy.is_none() => out.push(form.view()),
            (_, Some(detail)) => out.extend(self.detail_view(detail)),
            _ => out.extend(self.list_view()),
        }
        out
    }
}

impl Plugin for DockerPlugin {
    fn handle(&mut self, event: Event) -> Response {
        let requests = match event {
            Event::Init {
                lang,
                granted,
                docker_hosts,
                ..
            } => {
                self.english = lang != "fr";
                self.granted = granted;
                self.hosts = docker_hosts;
                let mut requests = Vec::new();
                if self.can(Permission::HostsRead) {
                    requests.push(Request::Hosts);
                }
                if self.can(Permission::Storage) {
                    requests.push(Request::StorageGet { key: "host".into() });
                }
                // Un seul hôte : choisi d'office (la connexion attend l'ouverture de la page).
                if self.hosts.len() == 1 {
                    self.host = self.hosts.first().copied();
                }
                requests
            }
            Event::Open { .. } => {
                if self.host.is_some() && self.waiting.is_empty() {
                    // La page revient à l'écran : un suivi coupé entre-temps repart.
                    self.renew_overview();
                    self.refresh()
                } else {
                    Vec::new()
                }
            }
            Event::Hosts { hosts } => {
                self.names = hosts
                    .into_iter()
                    .filter(|h| self.hosts.contains(&h.id))
                    .map(|h| (h.id, h.name))
                    .collect();
                Vec::new()
            }
            Event::Stored { key, value } if key == "host" => {
                let remembered = value.and_then(|v| v.parse().ok());
                if self.host.is_none()
                    && let Some(host) = remembered.filter(|h| self.hosts.contains(h))
                {
                    self.host = Some(host);
                }
                Vec::new()
            }
            Event::Stored { key, value } => {
                if !self.hook_address_read(&key, value.as_deref()) {
                    self.history_read(&key, value.as_deref());
                }
                Vec::new()
            }
            Event::Ui(ui) => self.on_ui(ui),
            Event::Navigate { back } => self.navigate(back),
            Event::DockerReply { id, status, body } => {
                if let Some(requests) = self.deploy_reply(&id, Ok((status, &body))) {
                    return self.respond(requests);
                }
                if let Some(requests) = self.tab_reply(&id, Ok((status, &body))) {
                    return self.respond(requests);
                }
                match self.list_reply(&id, Ok((status, &body))) {
                    Some((requests, false)) => return quiet(requests),
                    Some((requests, true)) => requests,
                    None => self.on_reply(id, status, body),
                }
            }
            Event::DockerOutput {
                id,
                status,
                stdout,
                stderr,
                ..
            } => match self.stack_output(&id, status, &stdout, &stderr) {
                Some(requests) => requests,
                None => {
                    self.projects_listed(&id, status, &stdout, &stderr);
                    Vec::new()
                }
            },
            Event::StackFile {
                id,
                content,
                version,
                place,
                ..
            } => {
                if let Some(requests) = self.hooks_env(&id, content.as_deref()) {
                    return self.respond(requests);
                }
                if !self.stack_file(&id, content, version, place) {
                    return quiet(Vec::new());
                }
                Vec::new()
            }
            Event::StackSaved { id, version, .. } => self.stack_saved(&id, version),
            Event::StackConflict { id, .. } => self.stack_conflict(&id),
            Event::DockerData { id, data } => {
                match self.events_data(&id, &data) {
                    Some((requests, true)) => return self.respond(requests),
                    Some((requests, false)) => return quiet(requests),
                    None => {}
                }
                match self.pull_data(&id, &data) {
                    Some(true) => return self.respond(Vec::new()),
                    Some(false) => return quiet(Vec::new()),
                    None => {}
                }
                match self.stack_data(&id, &data) {
                    Some(true) => return self.respond(Vec::new()),
                    Some(false) => return quiet(Vec::new()),
                    None => {}
                }
                if !self.on_data(&id, &data) {
                    return quiet(Vec::new());
                }
                Vec::new()
            }
            Event::DockerEnd { id, error } => {
                if self.events_ended(&id, error.as_deref()) {
                    return self.respond(Vec::new());
                }
                let pulled = self
                    .pull_ended(&id, error.as_deref())
                    .or_else(|| self.deploy_pull_ended(&id, error.as_deref()))
                    .or_else(|| self.browse_pull_ended(&id, error.as_deref()))
                    .or_else(|| self.hooks_pull_ended(&id, error.as_deref()));
                if let Some(requests) = pulled {
                    return self.respond(requests);
                }
                let reason = error.as_deref().unwrap_or("?");
                if let Some(requests) = self.deploy_reply(&id, Err(reason)) {
                    return self.respond(requests);
                }
                if let Some(requests) = self.tab_reply(&id, Err(reason)) {
                    return self.respond(requests);
                }
                if let Some(requests) = self.stack_ended(&id, reason) {
                    return self.respond(requests);
                }
                match self.list_reply(&id, Err(reason)) {
                    Some((requests, false)) => return quiet(requests),
                    Some((requests, true)) => requests,
                    None => {
                        self.on_end(&id, error);
                        Vec::new()
                    }
                }
            }
            Event::Timer { id } if id == deploy::TIMER => self.check_deploy(),
            Event::Timer { id } if id == hooks::TIMER => self.hooks_timer(),
            Event::Timer { id } => self.on_timer(&id),
            Event::Refused { request, reason } => {
                self.error = Some(format!("{request}: {reason}"));
                Vec::new()
            }
            _ => Vec::new(),
        };
        self.respond(requests)
    }
}

roselet_plugin_sdk::plugin!(DockerPlugin);

fn action(
    id: impl Into<String>,
    icon: Icon,
    label: &str,
    style: ButtonStyle,
    compact: bool,
) -> View {
    View::Action {
        id: id.into(),
        icon,
        label: label.into(),
        style,
        compact,
        enabled: true,
    }
}

fn caption(content: impl Into<String>) -> View {
    text(content, TextStyle::Caption)
}

fn status(text: impl Into<String>, tone: Tone) -> View {
    View::Status {
        text: text.into(),
        tone,
    }
}

/// Réponse qui laisse la page telle quelle.
fn quiet(requests: Vec<Request>) -> Response {
    Response {
        requests,
        ..Default::default()
    }
}

/// Nom de projet compose tel que Docker l'accepte (`[a-z0-9][a-z0-9_-]*`, 128 au plus) :
/// Roselet refuserait les autres.
pub fn is_project_name(name: &str) -> bool {
    let mut chars = name.chars();
    name.len() <= 128
        && chars
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// Nom ou id de conteneur accepté par Roselet pour `docker_shell`.
pub fn is_container_ref(name: &str) -> bool {
    let mut chars = name.chars();
    name.len() <= 128
        && chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// Chemins absolus d'une liste de fichiers compose séparés par des virgules.
pub fn config_paths(listed: &str) -> Vec<String> {
    listed
        .split(',')
        .map(str::trim)
        .filter(|f| f.starts_with('/') && !f.chars().any(char::is_control))
        .map(str::to_owned)
        .take(8)
        .collect()
}

/// Projets de `docker compose ls --format json` (`Name`, `Status`, `ConfigFiles` séparés
/// par des virgules) ; noms invalides et chemins non absolus écartés.
pub fn projects(json: &Value) -> Vec<Project> {
    json.as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let name = p["Name"].as_str()?.to_owned();
            if !is_project_name(&name) {
                return None;
            }
            let listed = p["ConfigFiles"].as_str().unwrap_or_default();
            Some(Project {
                name,
                status: p["Status"].as_str().unwrap_or_default().to_owned(),
                files: config_paths(listed),
                listed: listed.to_owned(),
            })
        })
        .collect()
}

/// Nom ou identifiant venu du serveur, utilisable dans un chemin : lettres, chiffres, `_.-:`,
/// 1 à 128 caractères, sans `..`.
pub fn is_safe_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | ':'))
}

/// Identifiant court (12 caractères, comme `docker ps`).
pub fn short(id: &str) -> &str {
    let id = id.strip_prefix("sha256:").unwrap_or(id);
    id.get(..12).unwrap_or(id)
}

/// Message d'erreur du démon (`{"message": …}`), sinon le corps tel quel (court).
pub fn daemon_message(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v["message"].as_str().map(str::to_owned))
        .unwrap_or_else(|| body.chars().take(300).collect())
}

pub fn containers(json: &Value) -> Vec<Container> {
    let Some(list) = json.as_array() else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|c| {
            let id = c["Id"].as_str()?;
            if !is_safe_name(id) {
                return None;
            }
            let name = c["Names"]
                .as_array()
                .and_then(|n| n.first())
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim_start_matches('/')
                .to_owned();
            let mut ports: Vec<String> = c["Ports"]
                .as_array()
                .map(|ports| {
                    ports
                        .iter()
                        .filter_map(|p| {
                            let private = p["PrivatePort"].as_u64()?;
                            let kind = p["Type"].as_str().unwrap_or("tcp");
                            Some(match p["PublicPort"].as_u64() {
                                Some(public) => format!("{public}→{private}/{kind}"),
                                None => format!("{private}/{kind}"),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            ports.sort();
            ports.dedup();
            Some(Container {
                id: id.to_owned(),
                name: if name.is_empty() {
                    short(id).to_owned()
                } else {
                    name
                },
                image: c["Image"].as_str().unwrap_or_default().to_owned(),
                state: c["State"].as_str().unwrap_or_default().to_owned(),
                status: c["Status"].as_str().unwrap_or_default().to_owned(),
                ports: ports.join(", "),
                project: c["Labels"]["com.docker.compose.project"]
                    .as_str()
                    .filter(|p| is_project_name(p))
                    .unwrap_or_default()
                    .to_owned(),
                created: c["Created"].as_i64().unwrap_or(0),
                image_id: c["ImageID"].as_str().unwrap_or_default().to_owned(),
                volumes: c["Mounts"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|m| m["Type"] == "volume")
                    .filter_map(|m| m["Name"].as_str().map(str::to_owned))
                    .collect(),
                networks: c["NetworkSettings"]["Networks"]
                    .as_object()
                    .into_iter()
                    .flatten()
                    .map(|(name, end)| {
                        let ip = end["IPAddress"].as_str().unwrap_or_default();
                        (name.clone(), ip.to_owned())
                    })
                    .collect(),
                config_files: c["Labels"]["com.docker.compose.project.config_files"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                helper: c["Labels"].get(browse::LABEL).is_some(),
            })
        })
        .collect()
}

/// Taille lisible (unités décimales, comme `docker images`).
pub fn size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "kB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit + 1 < UNITS.len() {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roselet_plugin_sdk::api::HostInfo;

    fn init(plugin: &mut DockerPlugin, hosts: Vec<u64>) -> Response {
        plugin.tab = Tab::Containers;
        plugin.handle(Event::Init {
            api: "0.2".into(),
            lang: "fr".into(),
            granted: vec![
                Permission::Docker,
                Permission::HostsRead,
                Permission::Storage,
            ],
            docker_hosts: hosts,
        })
    }

    fn texts(view: &View, out: &mut Vec<String>) {
        match view {
            View::Text { text, .. } | View::Badge { text, .. } | View::Status { text, .. } => {
                out.push(text.clone());
            }
            View::Button { label, .. } | View::Action { label, .. } => out.push(label.clone()),
            View::Log { lines } => out.extend(lines.iter().cloned()),
            View::Table { rows, .. } => out.extend(rows.iter().flat_map(|r| r.cells.clone())),
            View::Select { options, .. } => out.extend(options.iter().cloned()),
            _ => view.children().into_iter().for_each(|c| texts(c, out)),
        }
    }

    fn shown(response: &Response) -> String {
        let mut out = Vec::new();
        texts(response.view.as_ref().unwrap(), &mut out);
        out.join(" | ")
    }

    fn docker_ids(response: &Response) -> Vec<(String, String, String)> {
        response
            .requests
            .iter()
            .filter_map(|r| match r {
                Request::Docker {
                    id, method, path, ..
                } => Some((id.clone(), method.clone(), path.clone())),
                Request::DockerStream { id, path, .. } => {
                    Some((id.clone(), "STREAM".into(), path.clone()))
                }
                _ => None,
            })
            .collect()
    }

    fn click(plugin: &mut DockerPlugin, id: &str) -> Response {
        plugin.handle(Event::Ui(UiEvent::Click { id: id.into() }))
    }

    fn tab(plugin: &mut DockerPlugin, value: &str) -> Response {
        plugin.handle(Event::Ui(UiEvent::Select {
            id: "tab".into(),
            value: value.into(),
        }))
    }

    fn reply(plugin: &mut DockerPlugin, id: &str, status: u16, body: &str) -> Response {
        plugin.handle(Event::DockerReply {
            id: id.into(),
            status,
            body: body.into(),
        })
    }

    const CONTAINERS: &str = r#"[
        {"Id":"aaaaaaaaaaaa1111","Names":["/web"],"Image":"nginx:1.27","State":"running",
         "Status":"Up 2 hours","Ports":[{"PrivatePort":80,"PublicPort":8080,"Type":"tcp"},
         {"PrivatePort":80,"PublicPort":8080,"Type":"tcp"}]},
        {"Id":"bbbbbbbbbbbb2222","Names":["/db"],"Image":"postgres:16","State":"exited",
         "Status":"Exited (0) 3 days ago","Ports":[]},
        {"Id":"../../etc","Names":["/evil"],"Image":"x","State":"running","Status":"","Ports":[]}
    ]"#;

    #[test]
    fn without_a_ticked_host_the_page_says_how_to_allow_one() {
        let mut plugin = DockerPlugin::default();
        let response = init(&mut plugin, vec![]);
        assert!(
            shown(&response).contains("cochez les hôtes"),
            "{}",
            shown(&response)
        );
        assert!(docker_ids(&response).is_empty());
    }

    #[test]
    fn containers_are_listed_and_unsafe_ids_are_dropped() {
        let mut plugin = DockerPlugin::default();
        let response = init(&mut plugin, vec![4]);
        assert!(
            docker_ids(&response).is_empty(),
            "rien avant l'ouverture de la page"
        );
        plugin.handle(Event::Hosts {
            hosts: vec![HostInfo {
                id: 4,
                name: "prod".into(),
                address: "10.0.0.4".into(),
                port: 22,
                user: "admin".into(),
                folder: None,
                protocol: "ssh".into(),
            }],
        });
        let opened = plugin.handle(Event::Open {
            section: "main".into(),
        });
        let calls = docker_ids(&opened);
        assert_eq!(calls[0].2, "/containers/json?all=1");
        assert_eq!(calls[1].2, "/version");
        reply(
            &mut plugin,
            &calls[1].0,
            200,
            r#"{"Version":"27.3.1","ApiVersion":"1.47"}"#,
        );
        let listed = reply(&mut plugin, &calls[0].0, 200, CONTAINERS);
        let page = shown(&listed);
        assert!(
            page.contains("prod") && page.contains("Docker 27.3.1 · API 1.47"),
            "{page}"
        );
        assert!(page.contains("web") && page.contains("8080→80/tcp") && page.contains("db"));
        assert!(
            !page.contains("evil"),
            "identifiant dangereux écarté : {page}"
        );
        assert!(
            !page.contains("8080→80/tcp, 8080→80/tcp"),
            "ports en double : {page}"
        );
        // Une vieille réponse (autre id) ne remplace rien.
        let stale = reply(&mut plugin, "list-0", 200, "[]");
        assert!(shown(&stale).contains("web"));
    }

    #[test]
    fn a_container_opens_with_its_followed_log_and_actions() {
        let mut plugin = DockerPlugin::default();
        init(&mut plugin, vec![4]);
        let opened = plugin.handle(Event::Open {
            section: "main".into(),
        });
        let list = docker_ids(&opened)[0].0.clone();
        reply(&mut plugin, &list, 200, CONTAINERS);

        // Une ligne au nom dangereux n'ouvre rien.
        let evil = plugin.handle(Event::Ui(UiEvent::Row {
            id: "group:".into(),
            row: "../../etc".into(),
        }));
        assert!(evil.requests.is_empty());

        let chosen = plugin.handle(Event::Ui(UiEvent::Row {
            id: "group:".into(),
            row: "aaaaaaaaaaaa1111".into(),
        }));
        let stream = docker_ids(&chosen);
        assert_eq!(stream[0].1, "STREAM");
        assert!(
            stream[0]
                .2
                .starts_with("/containers/aaaaaaaaaaaa1111/logs?follow=1")
        );
        let logs = stream[0].0.clone();
        plugin.handle(Event::DockerData {
            id: logs.clone(),
            data: "GET / 200\nGET /fav".into(),
        });
        let page = plugin.handle(Event::DockerData {
            id: logs.clone(),
            data: "icon.ico 404\r\n".into(),
        });
        let text = shown(&page);
        assert!(
            text.contains("GET / 200") && text.contains("GET /favicon.ico 404"),
            "{text}"
        );
        assert!(
            text.contains("Arrêter") && text.contains("Redémarrer") && !text.contains("Démarrer |")
        );

        // Changer d'onglet arrête le suivi.
        let images = tab(&mut plugin, "tab-images");
        assert!(
            images
                .requests
                .contains(&Request::DockerCancel { id: logs })
        );
    }

    #[test]
    fn actions_and_removal_need_the_right_clicks() {
        let mut plugin = DockerPlugin::default();
        init(&mut plugin, vec![4]);
        let opened = plugin.handle(Event::Open {
            section: "main".into(),
        });
        reply(&mut plugin, &docker_ids(&opened)[0].0, 200, CONTAINERS);
        plugin.handle(Event::Ui(UiEvent::Row {
            id: "group:".into(),
            row: "bbbbbbbbbbbb2222".into(),
        }));
        let start = click(&mut plugin, "start");
        let call = &docker_ids(&start)[0];
        assert_eq!(
            (call.1.as_str(), call.2.as_str()),
            ("POST", "/containers/bbbbbbbbbbbb2222/start")
        );
        // Réussite : la liste est redemandée.
        let done = reply(&mut plugin, &call.0, 204, "");
        assert_eq!(docker_ids(&done)[0].2, "/containers/json?all=1");

        // Supprimer : premier clic = confirmation seulement.
        let first = click(&mut plugin, "remove");
        assert!(docker_ids(&first).is_empty());
        assert!(shown(&first).contains("Confirmer la suppression"));
        let second = click(&mut plugin, "remove");
        let delete = docker_ids(&second);
        assert_eq!(delete.last().unwrap().1, "DELETE");
        // Refus du démon : son message est affiché.
        let refused = reply(
            &mut plugin,
            &delete.last().unwrap().0,
            409,
            r#"{"message":"cannot remove container: container is running"}"#,
        );
        assert!(shown(&refused).contains("HTTP 409 : cannot remove container"));
        assert!(
            !shown(&refused).contains("Confirmer la suppression"),
            "confirmation retombée"
        );
    }

    #[test]
    fn a_stopped_container_stays_shown_and_its_log_follows_until_removed() {
        let mut plugin = DockerPlugin::default();
        init(&mut plugin, vec![4]);
        let opened = plugin.handle(Event::Open {
            section: "main".into(),
        });
        reply(&mut plugin, &docker_ids(&opened)[0].0, 200, CONTAINERS);
        let chosen = plugin.handle(Event::Ui(UiEvent::Row {
            id: "group:".into(),
            row: "aaaaaaaaaaaa1111".into(),
        }));
        let logs = docker_ids(&chosen)[0].0.clone();
        let stop = click(&mut plugin, "stop");
        let done = reply(&mut plugin, &docker_ids(&stop)[0].0, 204, "");
        // Les conteneurs arrêtés sont maintenant demandés aussi.
        let list = docker_ids(&done)[0].clone();
        assert_eq!(list.2, "/containers/json?all=1");
        // Même si la liste ne le montre pas encore, la fiche garde son nom.
        let page = reply(&mut plugin, &list.0, 200, "[]");
        assert!(shown(&page).contains("web"), "{}", shown(&page));

        // Supprimer : le suivi n'est arrêté qu'après l'accord de Docker.
        click(&mut plugin, "remove");
        let asked = click(&mut plugin, "remove");
        assert!(
            !asked
                .requests
                .contains(&Request::DockerCancel { id: logs.clone() })
        );
        let delete = docker_ids(&asked).last().unwrap().0.clone();
        let removed = reply(&mut plugin, &delete, 204, "");
        assert!(
            removed
                .requests
                .contains(&Request::DockerCancel { id: logs })
        );
        assert!(shown(&removed).contains("Supprimé."));
    }

    #[test]
    fn a_failed_connection_is_shown() {
        let mut plugin = DockerPlugin::default();
        init(&mut plugin, vec![4]);
        let opened = plugin.handle(Event::Open {
            section: "main".into(),
        });
        let failed = plugin.handle(Event::DockerEnd {
            id: docker_ids(&opened)[0].0.clone(),
            error: Some("the server refused to open the Docker socket".into()),
        });
        assert!(shown(&failed).contains("refused to open the Docker socket"));
    }

    #[test]
    fn names_from_the_server_are_checked_before_a_path() {
        for good in ["web", "sha256:0123abc", "my_vol.1-a"] {
            assert!(is_safe_name(good), "{good}");
        }
        for bad in [
            "",
            "../etc",
            "a/b",
            "a b",
            "x?y=1",
            "a#b",
            "a..b",
            &"x".repeat(129),
        ] {
            assert!(!is_safe_name(bad), "{bad}");
        }
    }

    #[test]
    fn the_shell_button_asks_roselet_for_a_shell_in_a_running_container() {
        let mut plugin = DockerPlugin::default();
        init(&mut plugin, vec![4]);
        let opened = plugin.handle(Event::Open {
            section: "main".into(),
        });
        let list = docker_ids(&opened)[0].0.clone();
        reply(&mut plugin, &list, 200, CONTAINERS);
        let chosen = plugin.handle(Event::Ui(UiEvent::Row {
            id: "group:".into(),
            row: "aaaaaaaaaaaa1111".into(),
        }));
        assert!(shown(&chosen).contains("Shell"));
        let shell = click(&mut plugin, "shell");
        assert!(
            shell.requests.contains(&Request::DockerShell {
                host: 4,
                container: "web".into()
            }),
            "{:?}",
            shell.requests
        );
        // Conteneur arrêté : pas de bouton Shell.
        let stopped = plugin.handle(Event::Ui(UiEvent::Row {
            id: "group:".into(),
            row: "bbbbbbbbbbbb2222".into(),
        }));
        assert!(!shown(&stopped).contains("Shell"), "{}", shown(&stopped));
    }
}
