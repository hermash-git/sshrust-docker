//! Plugin Docker de SSHRUST (étapes 28b et 28c) : conteneurs, images, volumes, réseaux et
//! projets compose des hôtes où l'utilisateur a permis Docker, shell dans un conteneur.
//!
//! Le plugin ne voit ni adresse ni secret : il envoie des requêtes de l'API Docker Engine
//! (méthode, chemin, corps) que SSHRUST vérifie puis fait passer par SA connexion SSH. Tout ce
//! qui vient du serveur (noms, identifiants) est revérifié avant d'entrer dans un chemin.

mod containers;
mod deploy;
mod detail;
mod form;
mod history;
mod lint;
mod stacks;

use std::collections::BTreeMap;

use serde_json::Value;
use sshrust_plugin_sdk::Plugin;
use sshrust_plugin_sdk::api::{
    ButtonStyle, ComposeAction, Event, Icon, Permission, Request, Response, TabItem, TableRow,
    TextStyle, Tone, UiEvent, View,
};
use sshrust_plugin_sdk::view::{button, card, column, muted, row, table, text};

use deploy::Deploy;
use detail::Detail;
use form::Form;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Tab {
    #[default]
    Containers,
    Images,
    Volumes,
    Networks,
    Compose,
}

impl Tab {
    const ALL: [Tab; 5] = [
        Self::Containers,
        Self::Images,
        Self::Volumes,
        Self::Networks,
        Self::Compose,
    ];

    fn id(self) -> &'static str {
        match self {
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
}

/// Projet listé par `docker compose ls --all --format json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    pub name: String,
    pub status: String,
    /// Fichiers compose (chemins absolus seulement).
    pub files: Vec<String>,
}

#[derive(Debug, Default)]
pub struct DockerPlugin {
    english: bool,
    granted: Vec<Permission>,
    /// Hôtes où Docker est permis (ordre de SSHRUST) et leurs noms quand on les connaît.
    hosts: Vec<u64>,
    names: BTreeMap<u64, String>,
    host: Option<u64>,
    tab: Tab,
    version: Option<String>,
    containers: Vec<Container>,
    /// Recherche, filtres, cases, relevés et actions de la liste des conteneurs.
    list: containers::List,
    images: Vec<TableRow>,
    volumes: Vec<TableRow>,
    networks: Vec<TableRow>,
    projects: Vec<Project>,
    /// Stack ouverte (fichiers, vérification, déploiement).
    stacks: stacks::Stacks,
    /// Ligne choisie dans les tableaux images, volumes, réseaux (suppression confirmée).
    selected: Option<String>,
    confirm_remove: bool,
    detail: Option<Detail>,
    /// « Nouveau conteneur » ou « Modifier et recréer » ouvert.
    form: Option<Form>,
    /// État du conteneur à recréer, en attendant son image.
    pending_inspect: Value,
    /// Création ou remplacement en cours, ou son échec encore affiché.
    deploy: Option<Deploy>,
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
            Tab::Containers => "/containers/json?all=1".into(),
            Tab::Images => "/images/json".into(),
            Tab::Volumes => "/volumes".into(),
            Tab::Networks => "/networks".into(),
            Tab::Compose => {
                let mut requests: Vec<Request> = self.list_projects().into_iter().collect();
                requests.extend(self.refresh_stack());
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
        self.host = host;
        self.version = None;
        self.containers.clear();
        self.list.reset();
        self.images.clear();
        self.volumes.clear();
        self.networks.clear();
        self.projects.clear();
        self.stacks = stacks::Stacks::default();
        self.detail = None;
        self.form = None;
        self.selected = None;
        self.confirm_remove = false;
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

    /// Suppression d'une image, d'un volume ou d'un réseau (deux clics).
    fn remove_selected(&mut self) -> Vec<Request> {
        let Some(name) = self.selected.clone() else {
            return Vec::new();
        };
        if !self.confirm_remove {
            self.confirm_remove = true;
            return Vec::new();
        }
        self.confirm_remove = false;
        let path = match self.tab {
            Tab::Images => format!("/images/{name}"),
            Tab::Volumes => format!("/volumes/{name}"),
            Tab::Networks => format!("/networks/{name}"),
            Tab::Containers | Tab::Compose => return Vec::new(),
        };
        self.call("remove", "DELETE", path).into_iter().collect()
    }

    fn on_ui(&mut self, event: UiEvent) -> Vec<Request> {
        if self.tab == Tab::Containers {
            if self.form_ui(&event) {
                return Vec::new();
            }
            if let Some(requests) = self.detail_ui(&event) {
                return requests;
            }
        }
        if let Some(requests) = self.stack_ui(&event) {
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
                let mut requests = self.stop_following();
                self.list.hide();
                if let Some(form) = &mut self.form {
                    form.park();
                }
                self.tab = tab;
                self.detail = None;
                self.selected = None;
                self.confirm_remove = false;
                self.notice = None;
                self.error = None;
                requests.extend(self.refresh());
                requests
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
                    "deploy-close" => {
                        self.close_deploy();
                        self.refresh()
                    }
                    "remove-selected" => self.remove_selected(),
                    "cancel-remove" => {
                        self.confirm_remove = false;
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
                self.confirm_remove = false;
                if id.starts_with("group:") {
                    self.open_container(row)
                } else {
                    // Les tableaux de la fiche ne se choisissent pas.
                    if matches!(id.as_str(), "images" | "volumes" | "networks") {
                        self.selected = Some(row);
                    }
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
            if purpose == "info" {
                return Vec::new();
            }
            if purpose == "form-image" {
                // Image supprimée depuis : le conteneur se recrée sans elle.
                self.open_form(&Value::Null);
                return Vec::new();
            }
            self.error = Some(format!("HTTP {status} : {}", daemon_message(&body)));
            self.notice = None;
            self.confirm_remove = false;
            if let Some(detail) = &mut self.detail {
                detail.confirm = None;
            }
            return Vec::new();
        }
        let json: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        if let Some(requests) = self.detail_reply(purpose, &json) {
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
                    Tab::Containers => {
                        self.containers = containers(&json);
                        let mut changed = false;
                        if let Some(detail) = &mut self.detail
                            && let Some(found) = self.containers.iter().find(|c| c.id == detail.id)
                        {
                            changed = detail.known.as_ref().map(|k| &k.state) != Some(&found.state);
                            detail.known = Some(found.clone());
                        }
                        let mut requests = self.list_read();
                        if changed {
                            requests.extend(self.refresh_detail());
                        }
                        return requests;
                    }
                    Tab::Images => self.images = images(&json),
                    Tab::Volumes => self.volumes = volumes(&json),
                    Tab::Networks => self.networks = networks(&json),
                    Tab::Compose => {}
                }
                Vec::new()
            }
            "stack-services" => {
                self.services_read(containers(&json));
                Vec::new()
            }
            "info" => self.clock_read(&json).into_iter().collect(),
            "form-networks" => {
                if let Some(form) = &mut self.form {
                    form.networks = self::networks(&json)
                        .into_iter()
                        .filter_map(|n| n.cells.into_iter().next())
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
                self.selected = None;
                requests.extend(self.refresh());
                requests
            }
            _ => Vec::new(),
        }
    }

    fn on_end(&mut self, id: &str, error: Option<String>) {
        if self.logs_ended(id, error.as_deref()) {
            return;
        }
        // Demande simple qui a échoué (connexion, socket refusé…).
        if self.purpose_of(id).is_some()
            && let Some(error) = error
        {
            self.error = Some(error);
        }
    }

    fn respond(&self, requests: Vec<Request>) -> Response {
        Response {
            view: Some(self.view()),
            requests,
            ..Default::default()
        }
    }

    fn view(&self) -> View {
        // Pas de titre : l’en-tête de SSHRUST porte déjà le nom du plugin.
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
                "Choisissez un hôte : SSHRUST s'y connecte (clé d'hôte et mot de passe comme pour un terminal).",
                "Choose a host: SSHRUST connects to it (host key and password as for a terminal).",
            )));
            return column(page);
        };
        let tabs = Tab::ALL.into_iter().map(|tab| {
            let (label, icon) = match tab {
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
            Tab::Containers => page.extend(self.containers_view()),
            Tab::Compose => page.extend(self.stacks_view()),
            tab => page.extend(self.other_view(tab)),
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

    fn other_view(&self, tab: Tab) -> Vec<View> {
        let (rows, columns, id) = match tab {
            Tab::Images => (
                &self.images,
                vec![
                    self.tr("Dépôt:étiquette", "Repository:tag"),
                    "ID",
                    self.tr("Taille", "Size"),
                ],
                "images",
            ),
            Tab::Volumes => (
                &self.volumes,
                vec![
                    self.tr("Nom", "Name"),
                    "Driver",
                    self.tr("Emplacement", "Mount point"),
                ],
                "volumes",
            ),
            _ => (
                &self.networks,
                vec![self.tr("Nom", "Name"), "Driver", self.tr("Portée", "Scope")],
                "networks",
            ),
        };
        let mut out = Vec::new();
        if rows.is_empty() {
            out.push(muted(if self.waiting.contains_key("list") {
                self.tr("Chargement…", "Loading…")
            } else {
                self.tr("Rien ici.", "Nothing here.")
            }));
            return out;
        }
        out.push(table(id, &columns, rows.clone()));
        if let Some(selected) = &self.selected {
            let label = rows
                .iter()
                .find(|r| &r.id == selected)
                .and_then(|r| r.cells.first().cloned())
                .unwrap_or_else(|| short(selected).to_owned());
            let mut actions = vec![text(label, TextStyle::Body)];
            if self.confirm_remove {
                actions.push(button(
                    "remove-selected",
                    self.tr("Confirmer la suppression", "Confirm removal"),
                    ButtonStyle::Danger,
                ));
                actions.push(button(
                    "cancel-remove",
                    self.tr("Annuler", "Cancel"),
                    ButtonStyle::Secondary,
                ));
            } else {
                actions.push(button(
                    "remove-selected",
                    self.tr("Supprimer", "Remove"),
                    ButtonStyle::Danger,
                ));
            }
            out.push(card(vec![row(actions)]));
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
                self.history_read(&key, value.as_deref());
                Vec::new()
            }
            Event::Ui(ui) => self.on_ui(ui),
            Event::DockerReply { id, status, body } => {
                if let Some(requests) = self.deploy_reply(&id, Ok((status, &body))) {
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
                if !self.stack_file(&id, content, version, place) {
                    return quiet(Vec::new());
                }
                Vec::new()
            }
            Event::StackSaved { id, version, .. } => self.stack_saved(&id, version),
            Event::StackConflict { id, .. } => self.stack_conflict(&id),
            Event::DockerData { id, data } => {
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
                let reason = error.as_deref().unwrap_or("?");
                if let Some(requests) = self.deploy_reply(&id, Err(reason)) {
                    return self.respond(requests);
                }
                if self.stack_ended(&id, reason) {
                    return self.respond(Vec::new());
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

sshrust_plugin_sdk::plugin!(DockerPlugin);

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
/// SSHRUST refuserait les autres.
pub fn is_project_name(name: &str) -> bool {
    let mut chars = name.chars();
    name.len() <= 128
        && chars
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// Nom ou id de conteneur accepté par SSHRUST pour `docker_shell`.
pub fn is_container_ref(name: &str) -> bool {
    let mut chars = name.chars();
    name.len() <= 128
        && chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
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
            let files = p["ConfigFiles"]
                .as_str()
                .unwrap_or_default()
                .split(',')
                .map(str::trim)
                .filter(|f| f.starts_with('/') && !f.chars().any(char::is_control))
                .map(str::to_owned)
                .take(8)
                .collect();
            Some(Project {
                name,
                status: p["Status"].as_str().unwrap_or_default().to_owned(),
                files,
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
            })
        })
        .collect()
}

pub fn images(json: &Value) -> Vec<TableRow> {
    let Some(list) = json.as_array() else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|i| {
            let id = i["Id"].as_str()?;
            if !is_safe_name(id) {
                return None;
            }
            let tags = i["RepoTags"]
                .as_array()
                .map(|t| {
                    t.iter()
                        .filter_map(Value::as_str)
                        .filter(|t| *t != "<none>:<none>")
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| "<none>".into());
            Some(TableRow {
                id: id.to_owned(),
                cells: vec![
                    tags,
                    short(id).to_owned(),
                    size(i["Size"].as_u64().unwrap_or(0)),
                ],
            })
        })
        .collect()
}

pub fn volumes(json: &Value) -> Vec<TableRow> {
    let Some(list) = json["Volumes"].as_array() else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|v| {
            let name = v["Name"].as_str()?;
            if !is_safe_name(name) {
                return None;
            }
            Some(TableRow {
                id: name.to_owned(),
                cells: vec![
                    name.to_owned(),
                    v["Driver"].as_str().unwrap_or_default().to_owned(),
                    v["Mountpoint"].as_str().unwrap_or_default().to_owned(),
                ],
            })
        })
        .collect()
}

pub fn networks(json: &Value) -> Vec<TableRow> {
    let Some(list) = json.as_array() else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|n| {
            let id = n["Id"].as_str()?;
            if !is_safe_name(id) {
                return None;
            }
            Some(TableRow {
                id: id.to_owned(),
                cells: vec![
                    n["Name"].as_str().unwrap_or_default().to_owned(),
                    n["Driver"].as_str().unwrap_or_default().to_owned(),
                    n["Scope"].as_str().unwrap_or_default().to_owned(),
                ],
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
    use sshrust_plugin_sdk::api::HostInfo;

    fn init(plugin: &mut DockerPlugin, hosts: Vec<u64>) -> Response {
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
    fn images_volumes_and_networks_are_read() {
        let images = images(&serde_json::json!([
            {"Id":"sha256:0123456789abcdef","RepoTags":["nginx:1.27"],"Size":192_000_000u64},
            {"Id":"sha256:fedcba9876543210","RepoTags":["<none>:<none>"],"Size":512}
        ]));
        assert_eq!(
            images[0].cells,
            vec!["nginx:1.27", "0123456789ab", "192.0 MB"]
        );
        assert_eq!(images[1].cells[0], "<none>");
        let volumes = volumes(&serde_json::json!({"Volumes":[
            {"Name":"pgdata","Driver":"local","Mountpoint":"/var/lib/docker/volumes/pgdata/_data"},
            {"Name":"a/../b","Driver":"local","Mountpoint":""}
        ]}));
        assert_eq!(volumes.len(), 1);
        let networks = networks(
            &serde_json::json!([{"Id":"abc123","Name":"bridge","Driver":"bridge","Scope":"local"}]),
        );
        assert_eq!(networks[0].cells, vec!["bridge", "bridge", "local"]);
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
    fn the_shell_button_asks_sshrust_for_a_shell_in_a_running_container() {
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
